//! The session's failure history: its entries, the capture every screen records through, and the notification a
//! capture may raise.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use ratatui_core::buffer::Buffer;
use ratatui_core::layout::{Constraint, Layout, Rect};
use ratatui_core::style::{Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_core::widgets::StatefulWidget;
use ratatui_widgets::paragraph::Paragraph;
use ratatui_widgets::table::{Cell, Row, Table, TableState};
use time::OffsetDateTime;

use crate::dashboard::keys::ActionId;
use crate::dashboard::terminal::{Key, KeyCode, Modifiers};
use crate::dashboard::text::safe;
use crate::dashboard::work::{Done, Work};
use crate::dashboard::{Notice, Screen, ScreenKind, Session, Severity, Transition};
use crate::services::provider::ProviderFailure;
use crate::termination::{ConfigError, InternalError, RepoError};

/// How long a fingerprint stays quiet after it notified.
pub(crate) const NOTIFY_TTL: Duration = Duration::from_secs(30);
/// How long a failure's notification stays open.
pub(crate) const NOTICE_LASTS: Duration = Duration::from_secs(6);

/// (subcommand, args, cwd): every failure with no call shares (None, [], None).
type Fingerprint = (Option<String>, Vec<String>, Option<PathBuf>);

/// Every failure of the session, oldest first and unbounded; nothing is persisted or exported.
#[derive(Debug, Default)]
pub(crate) struct History {
    entries: Vec<Entry>,
    /// `Clock::monotonic` at each fingerprint's last notification.
    last_notified: HashMap<Fingerprint, Duration>,
}

/// One failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub time: OffsetDateTime,
    /// The screen and action, and the target: "WorkspaceScreen.refresh(alpha/api)".
    pub location: String,
    /// The repository it concerned; `None` for a configuration or tmux failure.
    pub repository: Option<String>,
    pub message: String,
    pub program: Option<String>,
    pub subcommand: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// The exit code, or minus the signal number.
    pub exit: Option<i32>,
    pub stderr: Option<String>,
}

impl Entry {
    fn fingerprint(&self) -> Fingerprint {
        (self.subcommand.clone(), self.args.clone(), self.cwd.clone())
    }
}

/// What failed. The structured fields of a call are kept whole; nothing is truncated.
#[derive(Debug)]
pub(crate) enum Cause {
    /// Its program, subcommand, args, cwd, exit, and stderr are kept.
    Repo(Box<RepoError>),
    /// Git or a listing that could not run: the message only.
    Internal(Box<InternalError>),
    Config(Box<ConfigError>),
    /// A tmux probe.
    Tmux(ProviderFailure),
    /// A caller's own message.
    Other(String),
}

impl Cause {
    /// The notification title a screen gives a failure of this cause: `Config` "config error", `Tmux` "tmux
    /// error", every other "git error".
    pub(crate) fn title(&self) -> &'static str {
        match self {
            Self::Config(_) => "config error",
            Self::Tmux(_) => "tmux error",
            Self::Repo(_) | Self::Internal(_) | Self::Other(_) => "git error",
        }
    }

    fn message(&self) -> String {
        match self {
            Self::Repo(error) => error.to_string(),
            Self::Internal(error) => error.to_string(),
            Self::Config(error) => error.to_string(),
            Self::Tmux(failure) => failure.to_string(),
            Self::Other(message) => message.clone(),
        }
    }
}

/// A failure as a screen hands it to the history.
#[derive(Debug)]
pub(crate) struct Failure {
    pub location: String,
    pub repository: Option<String>,
    pub cause: Cause,
    /// The notification's title: "git error", "config error", "tmux error".
    pub title: &'static str,
}

impl History {
    /// Every entry, oldest first.
    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Empties the entries and the notification stamps: the next failure of any fingerprint notifies.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.last_notified.clear();
    }
}

/// Records `failure`, then raises its notification unless its fingerprint notified within [`NOTIFY_TTL`].
pub(crate) fn capture(session: &mut Session<'_>, failure: Failure) {
    let title = failure.title;
    if let Some(message) = record_entry(session, failure, Stamp::WhenDue) {
        let now = session.clock.monotonic();
        session.notices.notify(
            now,
            Notice {
                hidden_on: None,
                severity: Severity::Error,
                title: Some(title.to_owned()),
                text: format!("{}\nPress L for log", safe(&message)),
            },
            NOTICE_LASTS,
        );
    }
}

/// Records `failure` as [`capture`] does, including the ordinary rate limit, without raising a notice.
pub(crate) fn record(session: &mut Session<'_>, failure: Failure) {
    record_entry(session, failure, Stamp::WhenDue);
}

/// The caller posts its own notice on every occurrence, even inside an earlier notice's window.
pub(crate) fn record_notified(session: &mut Session<'_>, failure: Failure) {
    record_entry(session, failure, Stamp::Always);
}

enum Stamp {
    WhenDue,
    Always,
}

/// Keeps the entry and returns its message when the notification stamp advances.
fn record_entry(session: &mut Session<'_>, failure: Failure, stamp: Stamp) -> Option<String> {
    let Failure {
        location,
        repository,
        cause,
        ..
    } = failure;
    let message = cause.message();
    let mut entry = Entry {
        time: session.clock.now_local(),
        location,
        repository,
        message: message.clone(),
        program: None,
        subcommand: None,
        args: Vec::new(),
        cwd: None,
        exit: None,
        stderr: None,
    };
    if let Cause::Repo(error) = cause {
        let RepoError {
            program,
            subcommand,
            args,
            cwd,
            exit,
            stderr,
            ..
        } = *error;
        entry.program = program;
        entry.subcommand = subcommand;
        entry.args = args;
        entry.cwd = cwd;
        entry.exit = exit;
        entry.stderr = stderr;
    }
    let now = session.clock.monotonic();
    let fingerprint = entry.fingerprint();
    session.history.entries.push(entry);
    let due = session
        .history
        .last_notified
        .get(&fingerprint)
        .is_none_or(|last| now - *last > NOTIFY_TTL);
    if due || matches!(stamp, Stamp::Always) {
        session.history.last_notified.insert(fingerprint, now);
        Some(message)
    } else {
        None
    }
}

/// The text of the empty detail.
const EMPTY: &str = "No errors captured in this session.";
/// The table's column headings.
const HEADINGS: [&str; 5] = ["Time", "Where", "git", "Exit", "Message"];
/// The table's visible rows before the first draw measures them.
const FIRST_PAGE: usize = 10;
/// The table's visible width before the first draw measures it.
const FIRST_VIEW: usize = 80;
/// Cells between two columns.
const COLUMN_GAP: usize = 2;

/// The history screen: a copy of the session's entries, newest first, with a row cursor and the detail of the
/// selected row.
pub(crate) struct HistoryScreen {
    id: u64,
    /// The copy taken when the screen was built and on r and c, newest first.
    rows: Vec<Entry>,
    cursor: usize,
    /// Cells the table is scrolled left.
    scroll: usize,
    /// The table's visible rows and width, as the last draw measured them.
    page: usize,
    view: usize,
    /// The first row drawn: kept between draws so the cursor moves through the view.
    offset: usize,
}

impl HistoryScreen {
    pub(crate) fn new(id: u64, session: &Session<'_>) -> Self {
        let mut screen = Self {
            id,
            rows: Vec::new(),
            cursor: 0,
            scroll: 0,
            page: FIRST_PAGE,
            view: FIRST_VIEW,
            offset: 0,
        };
        screen.copy(session);
        screen
    }

    fn copy(&mut self, session: &Session<'_>) {
        self.rows = session.history.entries().iter().rev().cloned().collect();
        self.cursor = 0;
        self.offset = 0;
    }

    fn move_to(&mut self, row: usize) {
        self.cursor = row.min(self.rows.len().saturating_sub(1));
    }

    fn cells(entry: &Entry) -> [String; 5] {
        let git = match &entry.subcommand {
            Some(subcommand) => {
                let mut parts = vec![subcommand.as_str()];
                parts.extend(entry.args.iter().map(String::as_str));
                one_line(&parts.join(" "))
            }
            None => "—".to_owned(),
        };
        [
            clock(&entry.time),
            one_line(&entry.location),
            git,
            entry.exit.map_or_else(|| "—".to_owned(), |e| e.to_string()),
            one_line(&entry.message),
        ]
    }

    /// The table's cells, headings first, and each column's display width.
    fn grid(&self) -> (Vec<[String; 5]>, [u16; 5]) {
        let mut grid: Vec<[String; 5]> = vec![HEADINGS.map(str::to_owned)];
        grid.extend(self.rows.iter().map(Self::cells));
        let mut widths = [0u16; 5];
        for row in &grid {
            for (width, cell) in widths.iter_mut().zip(row) {
                let cell_width =
                    u16::try_from(Line::from(cell.as_str()).width()).unwrap_or(u16::MAX);
                *width = (*width).max(cell_width);
            }
        }
        (grid, widths)
    }

    /// The table's width in cells with every column in full.
    fn table_width(&self) -> usize {
        let (_, widths) = self.grid();
        widths.iter().map(|w| usize::from(*w)).sum::<usize>() + COLUMN_GAP * (widths.len() - 1)
    }

    /// The farthest the table scrolls left: what does not fit the width it was last drawn in.
    fn max_scroll(&self) -> usize {
        self.table_width().saturating_sub(self.view)
    }

    /// Draws the table at `area`: the whole table into a buffer of its own width, then the part from `scroll` on
    /// into the frame.
    fn draw_table(&mut self, frame: &mut Frame<'_>, area: Rect) {
        self.page = usize::from(area.height).saturating_sub(1).max(1);
        self.view = usize::from(area.width);
        self.scroll = self.scroll.min(self.max_scroll());
        if self.cursor < self.offset {
            self.offset = self.cursor;
        } else if self.cursor >= self.offset + self.page {
            self.offset = self.cursor + 1 - self.page;
        }
        let (grid, widths) = self.grid();
        let mut cells = grid.into_iter();
        let heading = cells.next().unwrap_or_default();
        let row = |texts: [String; 5]| Row::new(texts.map(Cell::from));
        let widget = Table::new(cells.map(row), widths.map(Constraint::Length))
            .header(row(heading).style(Style::default().add_modifier(Modifier::BOLD)))
            .column_spacing(COLUMN_GAP as u16)
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = TableState::default().with_offset(self.offset);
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
                let from = usize::from(x) + self.scroll;
                let Ok(from) = u16::try_from(from) else { break };
                if from >= whole.width {
                    break;
                }
                let mut cell = buffer[(from, y)].clone();
                // A wide glyph cut by the left edge leaves its trailing half: blank it.
                if x == 0 && self.scroll > 0 && cell.symbol().is_empty() {
                    cell.set_symbol(" ");
                }
                target[(area.x + x, area.y + y)] = cell;
            }
        }
    }

    fn detail(&self) -> Vec<Line<'static>> {
        let Some(entry) = self.rows.get(self.cursor) else {
            return vec![Line::from(Span::styled(
                EMPTY,
                Style::default().add_modifier(Modifier::DIM),
            ))];
        };
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut lines = Vec::new();
        for line in safe(&entry.message).split('\n') {
            lines.push(Line::from(Span::styled(line.to_owned(), bold)));
        }
        lines.push(Line::from(format!("when:   {}", iso(&entry.time))));
        lines.push(Line::from(format!("where:  {}", safe(&entry.location))));
        if let Some(repository) = &entry.repository {
            lines.push(Line::from(format!("repo:   {}", safe(repository))));
        }
        if let Some(subcommand) = &entry.subcommand {
            let mut parts: Vec<&str> = entry.program.as_deref().into_iter().collect();
            parts.push(subcommand);
            parts.extend(entry.args.iter().map(String::as_str));
            lines.push(Line::from(format!("cmd:    $ {}", safe(&parts.join(" ")))));
        }
        if let Some(cwd) = &entry.cwd {
            lines.push(Line::from(format!(
                "cwd:    {}",
                safe(&cwd.display().to_string())
            )));
        }
        if let Some(exit) = entry.exit {
            lines.push(Line::from(format!("exit:   {exit}")));
        }
        if let Some(stderr) = &entry.stderr {
            lines.push(Line::from(Span::styled("stderr:", bold)));
            for line in safe(stderr.trim()).split('\n') {
                lines.push(Line::from(line.to_owned()));
            }
        }
        lines
    }
}

/// The first line of `text`, sanitized.
fn one_line(text: &str) -> String {
    safe(text).split('\n').next().unwrap_or_default().to_owned()
}

fn clock(time: &OffsetDateTime) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        time.hour(),
        time.minute(),
        time.second()
    )
}

fn iso(time: &OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{}",
        time.year(),
        u8::from(time.month()),
        time.day(),
        clock(time)
    )
}

fn plain(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: Modifiers::default(),
    }
}

fn ctrl(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    }
}

/// The keys `on_key` takes: the one list `takes` answers from.
fn taken(key: Key) -> bool {
    [
        plain(KeyCode::Char('q')),
        plain(KeyCode::Char('c')),
        plain(KeyCode::Char('r')),
        plain(KeyCode::Up),
        plain(KeyCode::Down),
        plain(KeyCode::PageUp),
        plain(KeyCode::PageDown),
        ctrl(KeyCode::Home),
        ctrl(KeyCode::End),
        plain(KeyCode::Left),
        plain(KeyCode::Right),
        plain(KeyCode::Home),
        plain(KeyCode::End),
        plain(KeyCode::Tab),
        plain(KeyCode::BackTab),
        plain(KeyCode::Enter),
    ]
    .contains(&key)
}

impl Screen for HistoryScreen {
    fn id(&self) -> u64 {
        self.id
    }

    fn kind(&self) -> ScreenKind {
        ScreenKind::History
    }

    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>) {
        let [header, table, detail, _footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Percentage(50),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas::<4>(frame.area());
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                safe(&session.title).into_owned(),
                Style::default().add_modifier(Modifier::BOLD),
            ))),
            header,
        );
        self.draw_table(frame, table);
        frame.render_widget(Paragraph::new(self.detail()), detail);
    }

    fn on_action(&mut self, _: ActionId, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }

    fn on_key(
        &mut self,
        key: Key,
        session: &mut Session<'_>,
        _: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        if !taken(key) {
            return None;
        }
        let last = self.rows.len().saturating_sub(1);
        match (key.modifiers.ctrl, key.code) {
            (false, KeyCode::Char('q')) => return Some(Transition::Pop),
            (false, KeyCode::Char('c')) => {
                session.history.clear();
                self.copy(session);
            }
            (false, KeyCode::Char('r')) => self.copy(session),
            (false, KeyCode::Up) => self.move_to(self.cursor.saturating_sub(1)),
            (false, KeyCode::Down) => self.move_to(self.cursor + 1),
            (false, KeyCode::PageUp) => self.move_to(self.cursor.saturating_sub(self.page)),
            (false, KeyCode::PageDown) => self.move_to(self.cursor + self.page),
            (true, KeyCode::Home) => self.move_to(0),
            (true, KeyCode::End) => self.move_to(last),
            (false, KeyCode::Left) => self.scroll = self.scroll.saturating_sub(1),
            (false, KeyCode::Right) => self.scroll = (self.scroll + 1).min(self.max_scroll()),
            (false, KeyCode::Home) => self.scroll = 0,
            (false, KeyCode::End) => {
                self.scroll = self.max_scroll();
            }
            _ => {}
        }
        Some(Transition::Stay)
    }

    fn takes(&self, key: Key) -> bool {
        taken(key)
    }

    fn handles(&self, _: ActionId) -> bool {
        false
    }

    fn on_done(&mut self, _: Done, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }

    fn on_tick(&mut self, _: Duration, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }

    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        vec![
            (plain(KeyCode::Char('q')), "q".to_owned(), "Back"),
            (plain(KeyCode::Char('c')), "c".to_owned(), "Clear"),
            (plain(KeyCode::Char('r')), "r".to_owned(), "Refresh"),
        ]
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use time::UtcOffset;

    use super::*;
    use crate::config_load;
    use crate::dashboard::{Clock, Notices};
    use crate::files::MemoryFiles;
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::termination::RepoMessage;

    fn a_session(host: &MemoryHost, offset: UtcOffset) -> Session<'_> {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
        Session {
            init: Default::default(),
            title: "Winter Dashboard".to_owned(),
            launch: config_load::load(&files, Path::new("/ws")).expect("a workspace"),
            history: History::default(),
            notices: Notices::default(),
            clock: Clock::new(host, offset),
        }
    }

    fn call(args: &[&str]) -> RepoError {
        RepoError {
            message: RepoMessage::NoUrl {
                name: "api".to_owned(),
            },
            program: Some("git".to_owned()),
            subcommand: Some("fetch".to_owned()),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd: Some(PathBuf::from("/ws/api")),
            exit: Some(128),
            stderr: Some("fatal: nope".to_owned()),
        }
    }

    fn failure(cause: Cause) -> Failure {
        Failure {
            location: "WorkspaceScreen.refresh(alpha/api)".to_owned(),
            repository: Some("alpha/api".to_owned()),
            title: cause.title(),
            cause,
        }
    }

    fn repo(args: &[&str]) -> Failure {
        failure(Cause::Repo(Box::new(call(args))))
    }

    fn other(message: &str) -> Failure {
        failure(Cause::Other(message.to_owned()))
    }

    fn open_notices(session: &Session<'_>) -> Vec<Notice> {
        session
            .notices
            .open(session.clock.monotonic())
            .cloned()
            .collect()
    }

    #[test]
    fn the_first_failure_of_a_fingerprint_is_an_entry_and_a_titled_notice() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 1);
        let notices = open_notices(&session);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].severity, Severity::Error);
        assert_eq!(notices[0].title.as_deref(), Some("git error"));
        assert_eq!(
            notices[0].text,
            "no `url` declared in config; cannot clone\nPress L for log"
        );
        host.sleep(Duration::from_millis(5999));
        assert_eq!(open_notices(&session).len(), 1);
        host.sleep(Duration::from_millis(2));
        assert!(open_notices(&session).is_empty());
    }

    #[test]
    fn the_notice_text_is_sanitized_and_the_entry_message_is_whole() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, other("bad \u{1b}[31m"));
        assert_eq!(session.history.entries()[0].message, "bad \u{1b}[31m");
        assert_eq!(
            open_notices(&session)[0].text,
            "bad ^[[31m\nPress L for log"
        );
    }

    #[test]
    fn a_fingerprint_notifies_again_only_after_more_than_thirty_seconds() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, repo(&["origin"]));
        host.sleep(Duration::from_secs(10));
        capture(&mut session, repo(&["origin"]));
        host.sleep(Duration::from_secs(20));
        capture(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 3);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 1);
        host.sleep(Duration::from_secs(1));
        capture(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 4);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 2);
    }

    #[test]
    fn a_different_call_is_a_different_fingerprint() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, repo(&["origin"]));
        capture(&mut session, repo(&["upstream"]));
        assert_eq!(session.notices.open(Duration::ZERO).count(), 2);
    }

    #[test]
    fn failures_with_no_call_share_one_fingerprint() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, other("one"));
        host.sleep(Duration::from_secs(5));
        capture(
            &mut session,
            failure(Cause::Tmux(ProviderFailure {
                exit: 2,
                message: "two".to_owned(),
            })),
        );
        assert_eq!(session.history.entries().len(), 2);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 1);
    }

    #[test]
    fn record_adds_an_entry_stamps_the_fingerprint_and_raises_no_notice() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        record(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 1);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 0);
        host.sleep(Duration::from_secs(10));
        capture(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 2);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 0);
    }

    #[test]
    fn clear_empties_the_entries_and_the_stamps() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, repo(&["origin"]));
        capture(&mut session, other("one"));
        session.history.clear();
        assert!(session.history.entries().is_empty());
        capture(&mut session, repo(&["origin"]));
        capture(&mut session, other("one"));
        assert_eq!(session.history.entries().len(), 2);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 4);
    }

    #[test]
    fn a_repo_entry_carries_its_call_and_the_others_the_message_alone() {
        let host = MemoryHost::default();
        host.sleep(Duration::from_secs(3600));
        let offset = UtcOffset::from_hms(-8, 0, 0).expect("an offset");
        let mut session = a_session(&host, offset);
        capture(&mut session, repo(&["origin", "main"]));
        let entry = &session.history.entries()[0];
        assert_eq!(entry.time, host.now());
        assert_eq!(entry.time.offset(), offset);
        assert_eq!(entry.time.hour(), 17);
        assert_eq!(entry.location, "WorkspaceScreen.refresh(alpha/api)");
        assert_eq!(entry.repository.as_deref(), Some("alpha/api"));
        assert_eq!(entry.message, "no `url` declared in config; cannot clone");
        assert_eq!(entry.program.as_deref(), Some("git"));
        assert_eq!(entry.subcommand.as_deref(), Some("fetch"));
        assert_eq!(entry.args, ["origin", "main"]);
        assert_eq!(entry.cwd.as_deref(), Some(Path::new("/ws/api")));
        assert_eq!(entry.exit, Some(128));
        assert_eq!(entry.stderr.as_deref(), Some("fatal: nope"));

        let causes = [
            Cause::Config(Box::new(ConfigError::RootNotFound {
                start: PathBuf::from("/x"),
            })),
            Cause::Tmux(ProviderFailure {
                exit: 3,
                message: "no server".to_owned(),
            }),
            Cause::Internal(Box::new(InternalError::unexpected("lost"))),
            Cause::Other("mine".to_owned()),
        ];
        let messages = [
            "no workspace found: no .winter/config.toml at or above /x",
            "no server",
            "lost",
            "mine",
        ];
        for (cause, message) in causes.into_iter().zip(messages) {
            let mut fresh = a_session(&host, offset);
            record(&mut fresh, failure(cause));
            let entry = &fresh.history.entries()[0];
            assert!(entry.message.contains(message), "{}", entry.message);
            assert_eq!(entry.program, None);
            assert_eq!(entry.subcommand, None);
            assert!(entry.args.is_empty());
            assert_eq!(entry.cwd, None);
            assert_eq!(entry.exit, None);
            assert_eq!(entry.stderr, None);
        }
    }

    #[test]
    fn the_title_follows_the_cause() {
        let config = Cause::Config(Box::new(ConfigError::RootNotFound {
            start: PathBuf::from("/x"),
        }));
        let tmux = Cause::Tmux(ProviderFailure {
            exit: 1,
            message: String::new(),
        });
        assert_eq!(config.title(), "config error");
        assert_eq!(tmux.title(), "tmux error");
        assert_eq!(Cause::Repo(Box::new(call(&[]))).title(), "git error");
        assert_eq!(
            Cause::Internal(Box::new(InternalError::unexpected("x"))).title(),
            "git error"
        );
        assert_eq!(Cause::Other(String::new()).title(), "git error");
    }
    use std::io;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::thread;

    use ratatui_core::backend::TestBackend;
    use ratatui_core::terminal::Terminal;

    use crate::dashboard::work::SharedPorts;
    use crate::logging::{Level, Log};
    use crate::process::ProcessEnv;
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::trace::NoTrace;

    struct NoPrograms;

    impl RunPrograms for NoPrograms {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            Err(io::Error::other("no programs"))
        }
    }

    /// Runs `body` with a `Work` over a `MemoryFiles`, no programs, and `host`.
    fn with_work<R>(host: &MemoryHost, body: impl FnOnce(&mut Work<'_, '_>) -> R) -> R {
        let files = MemoryFiles::default();
        let env = ProcessEnv::from_vars([]);
        let stop = AtomicBool::new(false);
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let (sender, _done) = mpsc::channel();
            let mut work = Work::new(
                scope,
                &writer,
                &crate::dashboard::work::NO_HOMES,
                sender,
                &stop,
                SharedPorts {
                    files: &files,
                    programs: &NoPrograms,
                    tracer: &NoTrace,
                    host,
                    start: Path::new("/ws"),
                    env: &env,
                    log: Log {
                        threshold: Level::Warning,
                        switched: false,
                    },
                },
            );
            body(&mut work)
        })
    }

    fn drawn(screen: &mut HistoryScreen, session: &Session<'_>) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).expect("a terminal");
        terminal
            .draw(|frame| screen.render(frame, session))
            .expect("a draw");
        let buffer = terminal.backend().buffer();
        (0..24)
            .map(|y| {
                let mut row = String::new();
                let mut covered = 0;
                for x in 0..120 {
                    // The cells a wide glyph covers hold blanks the terminal never shows.
                    if covered > 0 {
                        covered -= 1;
                        continue;
                    }
                    let symbol = buffer[(x, y)].symbol();
                    covered = Line::from(symbol).width().saturating_sub(1);
                    row.push_str(symbol);
                }
                row.trim_end().to_owned()
            })
            .collect()
    }

    fn press(
        screen: &mut HistoryScreen,
        session: &mut Session<'_>,
        host: &MemoryHost,
        key: Key,
    ) -> Option<Transition> {
        with_work(host, |work| screen.on_key(key, session, work))
    }

    fn three_failures<'h>(host: &'h MemoryHost) -> Session<'h> {
        let mut session = a_session(host, UtcOffset::UTC);
        record(&mut session, repo(&["origin", "main"]));
        host.sleep(Duration::from_secs(1));
        record(&mut session, other("plain one"));
        host.sleep(Duration::from_secs(1));
        let config = Cause::Config(Box::new(ConfigError::RootNotFound {
            start: PathBuf::from("/x"),
        }));
        record(&mut session, failure(config));
        session
    }

    fn find<'a>(lines: &'a [String], needle: &str) -> &'a str {
        lines
            .iter()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no row with {needle:?} in {lines:#?}"))
    }

    #[test]
    fn a_detail_taller_than_the_screen_leaves_the_footer_row_empty() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        let mut failing = call(&["origin"]);
        failing.stderr = Some("fatal: nope\n".repeat(40));
        record(&mut session, failure(Cause::Repo(Box::new(failing))));
        let mut screen = HistoryScreen::new(1, &session);
        let lines = drawn(&mut screen, &session);
        assert_eq!(lines[22], "fatal: nope");
        assert_eq!(lines[23], "");
    }

    #[test]
    fn the_table_lists_failures_newest_first() {
        let host = MemoryHost::default();
        let session = three_failures(&host);
        let mut screen = HistoryScreen::new(5, &session);
        let lines = drawn(&mut screen, &session);
        assert_eq!(lines[0], "Winter Dashboard");
        assert!(lines[1].starts_with("Time"), "{}", lines[1]);
        assert!(lines[2].starts_with("00:00:02"), "{}", lines[2]);
        assert!(lines[2].contains("no workspace found"), "{}", lines[2]);
        assert!(lines[3].starts_with("00:00:01"), "{}", lines[3]);
        assert!(lines[4].starts_with("00:00:00"), "{}", lines[4]);
        let git = find(&lines, "00:00:00");
        assert!(git.contains("fetch origin main"), "{git}");
        assert!(git.contains("128"), "{git}");
        assert!(git.contains("no `url` declared"), "{git}");
        let none = find(&lines, "00:00:01");
        assert_eq!(none.matches('—').count(), 2, "{none}");
    }

    #[test]
    fn the_detail_of_a_repo_failure_lists_its_fields() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        let mut failing = call(&["origin", "main"]);
        failing.stderr = Some("\n fatal: first\nsecond \n\n".to_owned());
        record(&mut session, failure(Cause::Repo(Box::new(failing))));
        let mut screen = HistoryScreen::new(1, &session);
        let lines = drawn(&mut screen, &session);
        let from = lines
            .iter()
            .position(|l| l.starts_with("no `url`"))
            .expect("the message row");
        let detail: Vec<&str> = lines[from..].iter().map(String::as_str).collect();
        assert_eq!(
            detail[..8],
            [
                "no `url` declared in config; cannot clone",
                "when:   1970-01-01T00:00:00",
                "where:  WorkspaceScreen.refresh(alpha/api)",
                "repo:   alpha/api",
                "cmd:    $ git fetch origin main",
                "cwd:    /ws/api",
                "exit:   128",
                "stderr:",
            ]
        );
        assert_eq!(detail[8..10], ["fatal: first", "second"]);
        assert_eq!(detail[10], "");
    }

    #[test]
    fn the_detail_of_a_config_failure_has_when_and_where_alone() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        let config = Cause::Config(Box::new(ConfigError::RootNotFound {
            start: PathBuf::from("/x"),
        }));
        let mut entry = failure(config);
        entry.repository = None;
        record(&mut session, entry);
        let mut screen = HistoryScreen::new(1, &session);
        let lines = drawn(&mut screen, &session);
        let from = lines
            .iter()
            .position(|l| l.starts_with("when:"))
            .expect("when");
        assert!(lines[from + 1].starts_with("where:"));
        assert_eq!(lines[from + 2], "");
    }

    #[test]
    fn a_message_of_several_lines_is_one_table_row_and_several_detail_rows() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        record(&mut session, other("top\nbottom"));
        let mut screen = HistoryScreen::new(1, &session);
        let lines = drawn(&mut screen, &session);
        assert!(find(&lines, "00:00:00").ends_with("top"));
        assert!(lines.iter().any(|l| l == "bottom"));
    }

    #[test]
    fn an_empty_history_draws_no_row_and_the_dim_empty_text() {
        let host = MemoryHost::default();
        let session = a_session(&host, UtcOffset::UTC);
        let mut screen = HistoryScreen::new(1, &session);
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).expect("a terminal");
        terminal
            .draw(|frame| screen.render(frame, &session))
            .expect("a draw");
        let buffer = terminal.backend().buffer();
        let lines = drawn(&mut screen, &session);
        assert_eq!(lines[2], "");
        let y = lines.iter().position(|l| l == EMPTY).expect("empty text");
        assert!(buffer[(0, y as u16)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn a_failure_shows_only_after_r_and_c_clears_the_history() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        let mut screen = HistoryScreen::new(1, &session);
        capture(&mut session, other("late"));
        assert!(drawn(&mut screen, &session).iter().any(|l| l == EMPTY));
        press(&mut screen, &mut session, &host, plain(KeyCode::Char('r')));
        let lines = drawn(&mut screen, &session);
        assert!(lines.iter().any(|l| l.contains("late")));
        assert!(!lines.iter().any(|l| l == EMPTY));
        press(&mut screen, &mut session, &host, plain(KeyCode::Char('c')));
        assert!(drawn(&mut screen, &session).iter().any(|l| l == EMPTY));
        assert!(session.history.entries().is_empty());
        // The stamps went too: the same failure notifies again at once.
        let before = session.notices.open(Duration::ZERO).count();
        capture(&mut session, other("late"));
        assert_eq!(session.notices.open(Duration::ZERO).count(), before + 1);
    }

    #[test]
    fn the_cursor_moves_and_the_detail_follows() {
        let host = MemoryHost::default();
        let mut session = three_failures(&host);
        let mut screen = HistoryScreen::new(1, &session);
        let detail_of = |screen: &mut HistoryScreen, session: &Session<'_>| {
            find(&drawn(screen, session), "when:").to_owned()
        };
        assert!(detail_of(&mut screen, &session).ends_with("00:00:02"));
        for (key, time) in [
            (plain(KeyCode::Down), "00:00:01"),
            (plain(KeyCode::Down), "00:00:00"),
            (plain(KeyCode::Down), "00:00:00"),
            (plain(KeyCode::Up), "00:00:01"),
            (ctrl(KeyCode::Home), "00:00:02"),
            (ctrl(KeyCode::End), "00:00:00"),
            (plain(KeyCode::PageUp), "00:00:02"),
            (plain(KeyCode::PageDown), "00:00:00"),
        ] {
            assert_eq!(
                press(&mut screen, &mut session, &host, key).map(|t| matches!(t, Transition::Stay)),
                Some(true)
            );
            assert!(detail_of(&mut screen, &session).ends_with(time), "{key:?}");
        }
    }

    #[test]
    fn left_right_home_and_end_scroll_the_table_alone() {
        let host = MemoryHost::default();
        let mut session = three_failures(&host);
        let mut screen = HistoryScreen::new(1, &session);
        press(&mut screen, &mut session, &host, plain(KeyCode::Right));
        let lines = drawn(&mut screen, &session);
        assert!(lines[1].starts_with("ime"), "{}", lines[1]);
        press(&mut screen, &mut session, &host, plain(KeyCode::Left));
        press(&mut screen, &mut session, &host, plain(KeyCode::Left));
        assert!(drawn(&mut screen, &session)[1].starts_with("Time"));
        press(&mut screen, &mut session, &host, plain(KeyCode::End));
        let lines = drawn(&mut screen, &session);
        assert!(!lines[1].contains("Time"));
        assert!(find(&lines, "when:").ends_with("00:00:02"));
        press(&mut screen, &mut session, &host, plain(KeyCode::Home));
        assert!(drawn(&mut screen, &session)[1].starts_with("Time"));
    }

    #[test]
    fn q_pops_and_the_rest_of_the_keys_are_taken_or_refused_together() {
        let host = MemoryHost::default();
        let mut session = three_failures(&host);
        let mut screen = HistoryScreen::new(1, &session);
        assert!(matches!(
            press(&mut screen, &mut session, &host, plain(KeyCode::Char('q'))),
            Some(Transition::Pop)
        ));
        for code in [KeyCode::Tab, KeyCode::BackTab, KeyCode::Enter] {
            assert!(matches!(
                press(&mut screen, &mut session, &host, plain(code)),
                Some(Transition::Stay)
            ));
            assert_eq!(screen.cursor, 0);
        }
        let x = plain(KeyCode::Char('x'));
        assert!(press(&mut screen, &mut session, &host, x).is_none());
        assert!(!screen.takes(x));
        for key in [
            plain(KeyCode::Char('q')),
            plain(KeyCode::Char('c')),
            plain(KeyCode::Char('r')),
            plain(KeyCode::Up),
            plain(KeyCode::Down),
            plain(KeyCode::PageUp),
            plain(KeyCode::PageDown),
            ctrl(KeyCode::Home),
            ctrl(KeyCode::End),
            plain(KeyCode::Left),
            plain(KeyCode::Right),
            plain(KeyCode::Home),
            plain(KeyCode::End),
            plain(KeyCode::Tab),
            plain(KeyCode::BackTab),
            plain(KeyCode::Enter),
        ] {
            assert!(screen.takes(key), "{key:?}");
            assert!(press(&mut screen, &mut session, &host, key).is_some());
        }
        assert!(!screen.takes(ctrl(KeyCode::Char('q'))));
        assert!(!screen.handles(ActionId("workspace.refresh")));
        {
            use crate::dashboard::keys::KeyDispatch;
            let map = crate::dashboard::default_test_keymap();
            assert_eq!(
                crate::dashboard::footer(&screen, &map.natives(screen.kind())),
                [
                    ("q".into(), "Back"),
                    ("c".into(), "Clear"),
                    ("r".into(), "Refresh")
                ]
            );
        }
    }

    #[test]
    fn a_message_holding_escape_is_drawn_with_a_caret() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        record(&mut session, other("bad \u{1b}[31m"));
        let mut screen = HistoryScreen::new(1, &session);
        let lines = drawn(&mut screen, &session);
        assert!(find(&lines, "00:00:00").ends_with("bad ^[[31m"));
        assert!(lines.iter().any(|l| l == "bad ^[[31m"));
        assert!(!lines.iter().any(|l| l.contains('\u{1b}')));
    }
    #[test]
    fn moving_up_inside_the_view_keeps_the_view_still() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        for n in 0..30 {
            record(&mut session, other(&format!("failure {n:02}")));
        }
        let mut screen = HistoryScreen::new(1, &session);
        drawn(&mut screen, &session);
        let page = screen.page;
        for _ in 0..page + 3 {
            press(&mut screen, &mut session, &host, plain(KeyCode::Down));
            drawn(&mut screen, &session);
        }
        let offset = screen.offset;
        assert!(offset > 0);
        press(&mut screen, &mut session, &host, plain(KeyCode::Up));
        drawn(&mut screen, &session);
        assert_eq!(
            screen.offset, offset,
            "the view stays while the cursor climbs"
        );
        for _ in 0..page {
            press(&mut screen, &mut session, &host, plain(KeyCode::Up));
        }
        drawn(&mut screen, &session);
        assert_eq!(
            screen.offset, screen.cursor,
            "the view follows past its top"
        );
    }

    #[test]
    fn wide_glyphs_keep_the_columns_aligned() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        for (location, message) in [("日本語", "wide"), ("abcdef", "narrow")] {
            let mut entry = other(message);
            entry.location = location.to_owned();
            record(&mut session, entry);
        }
        let mut screen = HistoryScreen::new(1, &session);
        let lines = drawn(&mut screen, &session);
        // The Message column starts at one cell whatever the Where column holds.
        let message_at = |row: &str, message: &str| {
            let head = row.split(message).next().unwrap_or_default();
            ratatui_core::text::Line::from(head).width()
        };
        assert_eq!(
            message_at(find(&lines, "wide"), "wide"),
            message_at(find(&lines, "narrow"), "narrow")
        );
    }
}
