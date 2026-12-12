//! The repository detail both detail screens show below their header: the read of one checkout's branch, upstream,
//! changed paths, and commit graph, and the drawing of it.

use std::path::Path;

use ratatui_core::layout::{Constraint, Layout, Rect};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::paragraph::Paragraph;

use super::collect::cause;
use super::history::Cause;
use super::text::safe;
use super::work::WorkerPorts;
use crate::git::{self, GitFailure};
use crate::locations;
use crate::status::against_main;
use crate::targets;

/// The changed paths the detail lists before it counts the rest.
pub(crate) const MODIFIED_SHOWN: usize = 15;
/// The commits of the graph drawn from `HEAD`.
pub(crate) const HEAD_GRAPH: usize = 30;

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

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use ratatui_core::backend::TestBackend;
    use ratatui_core::terminal::Terminal;

    use super::*;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::ProcessEnv;
    use crate::programs::{Call, Exit, Finished, RunPrograms};
    use crate::services::host::MemoryHost;
    use crate::trace::NoTrace;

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
