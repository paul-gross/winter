//! The marks every screen draws for a read repository or environment, and the refresh status beside them.

use std::time::Duration;

use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::text::{Line, Span};

use super::collect::{Environment, Following, Project, Read, TmuxState};
use super::text::safe;
use crate::status::Probed;

/// How often the workspace screen refreshes on its own.
pub(crate) const POLL: Duration = Duration::from_secs(30);

/// One frame per 100 ms of a running refresh.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const SPINNER_STEP: Duration = Duration::from_millis(100);

/// A text-style pushpin; an unpinned name is padded with three spaces.
pub(crate) const PIN: &str = "\u{1F4CC}\u{FE0E} ";
const UNPINNED: &str = "   ";

/// The dark orange of an upstream not pushed yet.
const ORANGE: Color = Color::Indexed(208);

/// When the refresh status last changed, as durations on the dashboard's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Poll {
    /// Whether the first tick has come: it starts a refresh at once and anchors the schedule.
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

    /// Whether the tick at `now` starts a refresh, and the schedule moved past it when it does: the first tick
    /// always, then every [`POLL`] from that tick, never while a refresh of the screen runs (`running`).
    pub(crate) fn due(&mut self, now: Duration, running: bool) -> bool {
        if !self.begun {
            self.begun = true;
            self.next = now + POLL;
            return true;
        }
        if running || now < self.next {
            return false;
        }
        let missed = (now - self.next).as_nanos() / POLL.as_nanos() + 1;
        self.next += POLL * u32::try_from(missed).unwrap_or(u32::MAX);
        true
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
    let pin = if project.pinned { PIN } else { UNPINNED };
    let mut spans = vec![Span::raw(format!("{pin}{}", safe(&project.name)))];
    spans.extend(source_mark(project));
    Line::from(spans)
}

/// The tmux state of an environment as a one-character badge.
pub(crate) fn tmux_badge(state: TmuxState) -> &'static str {
    match state {
        TmuxState::Running => "●",
        TmuxState::Stopped => "○",
        TmuxState::Unknown => "?",
    }
}

/// An environment's title: its name with the first character upper-cased and the rest lower-cased, then its
/// tmux badge when it has one and `badge` is set.
pub(crate) fn env_title(environment: &Environment, badge: bool) -> String {
    let name = safe(&environment.name);
    let mut chars = name.chars();
    let mut title: String = chars
        .next()
        .map(|first| {
            first
                .to_uppercase()
                .chain(chars.flat_map(char::to_lowercase))
                .collect()
        })
        .unwrap_or_default();
    if let (true, Some(state)) = (badge, environment.tmux) {
        title.push(' ');
        title.push_str(tmux_badge(state));
    }
    title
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
                format!("{}+{others}", safe(branch))
            } else {
                safe(branch).into_owned()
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

/// The refresh status at `now`: the spinner while a refresh runs, otherwise the seconds to the next poll.
pub(crate) fn refresh_status(poll: &Poll, now: Duration) -> Line<'static> {
    match poll.running_since {
        Some(since) => Line::from(vec![
            Span::styled(
                spinner_frame(since, now).to_string(),
                Style::new().fg(Color::Cyan),
            ),
            Span::styled(" refreshing…", dim()),
        ]),
        None => {
            let left = POLL.saturating_sub(now.saturating_sub(poll.finished_at));
            Line::from(Span::styled(format!("{}s", left.as_secs()), dim()))
        }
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
    fn a_project_label_pads_the_unpinned_and_pins_the_pinned() {
        let mut p = project(Read::Absent);
        assert_eq!(text(&project_label(&p)), "   p");
        p.pinned = true;
        assert_eq!(text(&project_label(&p)), format!("{PIN}p"));
    }

    fn env(name: &str, tmux: Option<TmuxState>) -> Environment {
        Environment {
            name: name.into(),
            state: super::super::collect::EnvState::Unreadable,
            tmux,
        }
    }

    #[test]
    fn the_env_title_is_capitalised_with_its_badge() {
        assert_eq!(
            env_title(&env("ALPHA", Some(TmuxState::Running)), true),
            "Alpha ●"
        );
        assert_eq!(
            env_title(&env("ALPHA", Some(TmuxState::Stopped)), true),
            "Alpha ○"
        );
        assert_eq!(
            env_title(&env("ALPHA", Some(TmuxState::Unknown)), true),
            "Alpha ?"
        );
        assert_eq!(env_title(&env("ALPHA", None), true), "Alpha");
        assert_eq!(
            env_title(&env("ALPHA", Some(TmuxState::Running)), false),
            "Alpha"
        );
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
    fn a_running_refresh_shows_the_spinner_frame_and_refreshing() {
        let poll = Poll {
            begun: true,
            next: Duration::ZERO,
            running_since: Some(Duration::from_secs(10)),
            finished_at: Duration::ZERO,
        };
        let line = refresh_status(&poll, Duration::from_millis(10_250));
        assert_eq!(line.spans[0].content, "⠹");
        assert_eq!(fg(&line.spans[0]), Some(Color::Cyan));
        assert_eq!(line.spans[1].content, " refreshing…");
        assert!(line.spans[1].style.add_modifier.contains(Modifier::DIM));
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
