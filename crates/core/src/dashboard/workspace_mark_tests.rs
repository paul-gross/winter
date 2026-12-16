//! How the overview draws observation marks, as cells of the drawn buffer.

use ratatui_core::buffer::Buffer;
use ratatui_core::style::{Color, Modifier};

use super::*;

const BOTH: &str = "\"worktree\", \"environment\"";
const WORKTREE: &str = "\"worktree\"";
const LONG: &str = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";

fn named(subject: &str) -> Value {
    json!({"spans": [{"text": format!("#{subject}"), "tone": "normal"}]})
}

fn long(_: &str) -> Value {
    json!({"spans": [{"text": LONG, "tone": "normal"}]})
}

fn escape(_: &str) -> Value {
    json!({"spans": [{"text": "\u{1b}[31mX", "tone": "normal"}]})
}

/// A failed api, an empty web, and docs in every tone.
fn states(subject: &str) -> Value {
    match subject {
        "aa" => json!({"error": "down"}),
        "aw" => json!({"empty": true}),
        _ => json!({"spans": [
            {"text": "N", "tone": "normal"},
            {"text": "M", "tone": "muted"},
            {"text": "A", "tone": "accent"},
            {"text": "S", "tone": "success"},
            {"text": "W", "tone": "warning"},
            {"text": "E", "tone": "error"},
        ]}),
    }
}

fn scripted(rig: &Rig, first: Script, second: Script) {
    rig.programs.short.store(true, Ordering::SeqCst);
    *locked(&rig.programs.scripts) = vec![(FIRST, first), (SECOND, second)];
}

fn draw(run: &mut Run<'_, '_>, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| run.screen.render(frame, &run.session))
        .expect("draw");
    terminal.backend().buffer().clone()
}

fn lines(buffer: &Buffer) -> Vec<String> {
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect()
}

/// The column and row where `needle` is first drawn.
#[track_caller]
fn locate(buffer: &Buffer, needle: &str) -> (u16, u16) {
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            let suffix: String = (x..buffer.area.width)
                .map(|at| buffer[(at, y)].symbol())
                .collect();
            if suffix.starts_with(needle) {
                return (x, y);
            }
        }
    }
    panic!("missing {needle:?}\n{}", lines(buffer).join("\n"));
}

/// The first row drawing `needle`.
#[track_caller]
fn line(buffer: &Buffer, needle: &str) -> String {
    lines(buffer).swap_remove(usize::from(locate(buffer, needle).1))
}

#[track_caller]
fn holds(line: &str, parts: &[&str]) {
    let mut rest = line;
    for part in parts {
        let at = rest
            .find(part)
            .unwrap_or_else(|| panic!("missing {part:?} in order in {line:?}"));
        rest = &rest[at + part.len()..];
    }
}

fn marked(native: &str, subject: &str) -> String {
    format!("{native} {FIRST}:#{subject} {SECOND}:#{subject}")
}

#[test]
fn every_layout_keeps_each_segment_after_the_native_status_of_its_place() {
    let rig = Rig::build(&["alpha", "beta"], BOTH, &["/ws/alpha/docs"]);
    scripted(&rig, named, named);
    *locked(&rig.programs.changed) = Some("/ws/alpha/web");
    run(&rig, |run| {
        run.open();
        run.settle();
        let calls = locked(&run.rig.programs.calls).len();
        let mut drawn = Vec::new();

        for _ in 0..4 {
            run.screen.on_action(
                ActionId("workspace.cycle_layout"),
                &mut run.session,
                &mut run.work,
            );
            let layout = run.screen.layout(run.screen.overview().expect("accepted"));
            drawn.push(layout);
            let b = draw(run, 200, 45);
            let (alpha, beta) = (marked("Alpha", "a"), marked("Beta", "b"));
            match layout {
                DashboardLayout::ReposAsColumns => {
                    holds(
                        &line(&b, "Alpha"),
                        &[&alpha, &marked("·", "aa"), &marked("1 file", "aw"), "  -  "],
                    );
                    holds(
                        &line(&b, "Beta"),
                        &[
                            &beta,
                            &marked("·", "ba"),
                            &marked("·", "bw"),
                            &marked("·", "bd"),
                        ],
                    );
                }
                DashboardLayout::ReposAsRows => {
                    holds(&line(&b, "Alpha"), &[&alpha, &beta]);
                    holds(&line(&b, "#aa"), &[&marked("·", "aa"), &marked("·", "ba")]);
                    holds(
                        &line(&b, "#aw"),
                        &[&marked("1 file", "aw"), &marked("·", "bw")],
                    );
                    holds(&line(&b, "#bd"), &["docs", "  -  ", &marked("·", "bd")]);
                }
                DashboardLayout::List => {
                    holds(&line(&b, "#aa"), &[&alpha, "api", &marked("·", "aa")]);
                    holds(&line(&b, "#aw"), &["web", &marked("1 file", "aw")]);
                    holds(&line(&b, "#ba"), &[&beta, "api", &marked("·", "ba")]);
                    holds(&line(&b, "#bd"), &["docs", &marked("·", "bd")]);
                    holds(&line(&b, "#aw"), &["web", "origin/topic"]);
                }
                DashboardLayout::Auto => panic!("resolved"),
            }
            let all = lines(&b).join("\n");
            assert!(!all.contains("#ad"), "an absent worktree: {all}");
        }

        for layout in [
            DashboardLayout::ReposAsColumns,
            DashboardLayout::ReposAsRows,
            DashboardLayout::List,
        ] {
            assert!(drawn.contains(&layout));
        }
        assert!(run.work.idle());
        assert_eq!(locked(&run.rig.programs.calls).len(), calls);
    });
}

#[test]
fn a_wide_marked_line_is_clipped_at_the_cap_and_other_columns_keep_their_width() {
    let rig = Rig::build(&["alpha"], WORKTREE, &[]);
    scripted(&rig, long, long);
    *locked(&rig.programs.changed) = Some("/ws/alpha/web");
    run(&rig, |run| {
        run.open();
        run.settle();
        run.screen.chosen = DashboardLayout::ReposAsColumns;

        let b = draw(run, 200, 45);

        let environment = locate(&b, "Environment").0;
        let (api, web) = (locate(&b, "api").0, locate(&b, "web").0);
        assert_eq!(api - environment, 22);
        assert_eq!(web - api, 40);
        let row = locate(&b, "Alpha").1;
        let cell: String = (web - 1..web + 39).map(|x| b[(x, row)].symbol()).collect();
        assert!(cell.starts_with(" 1 file alpha-p:xxx"), "{cell:?}");
        assert!(cell.ends_with("x… "), "{cell:?}");
    });
}

#[test]
fn a_narrow_terminal_scrolls_to_the_focused_cells_native_status() {
    let rig = Rig::build(&["alpha"], WORKTREE, &[]);
    scripted(&rig, long, long);
    *locked(&rig.programs.changed) = Some("/ws/alpha/web");
    run(&rig, |run| {
        run.open();
        run.settle();
        run.screen.chosen = DashboardLayout::ReposAsColumns;
        run.screen.focus = Focus::Grid;

        // The view starts at the environment names, then moves to a column wider than the narrow terminal.
        for width in [90, 36] {
            for (column, native) in [
                (0, "Alpha"),
                (1, "· alpha-p:xxxxxxxxxx"),
                (2, "1 file alpha-p:"),
            ] {
                run.screen.grid_cursor = (0, column);
                let b = draw(run, width, 30);
                holds(&lines(&b).join("\n"), &[native]);
            }
        }
    });
}

#[test]
fn a_span_holding_an_escape_sequence_draws_as_text() {
    let rig = Rig::build(&["alpha"], WORKTREE, &[]);
    scripted(&rig, escape, escape);
    run(&rig, |run| {
        run.open();
        run.settle();

        let b = draw(run, 200, 45);

        let (x, y) = locate(&b, "alpha-p:^[[31mX");
        let drawn = &b[(x + 14, y)];
        assert_eq!(drawn.symbol(), "X");
        assert_ne!(drawn.fg, Color::Red);
        assert!(
            b.content
                .iter()
                .all(|cell| !cell.symbol().chars().any(char::is_control))
        );
    });
}

#[test]
fn spans_empty_failed_unavailable_and_waiting_draw_distinctly() {
    let rig = Rig::build(&["alpha", "beta"], WORKTREE, &[]);
    scripted(&rig, states, named);
    *locked(&rig.programs.broken) = Some("/ws/beta/api");
    run(&rig, |run| {
        run.screen.chosen = DashboardLayout::ReposAsColumns;
        run.screen.hidden(Duration::ZERO, &mut run.work);
        run.open();
        run.settle();

        let b = draw(run, 200, 45);
        holds(&line(&b, "Alpha"), &["· alpha-p:~ zeta-p:~"]);
        let (x, y) = locate(&b, "alpha-p:~");
        assert!(b[(x + 8, y)].modifier.contains(Modifier::DIM));
        holds(&line(&b, "Beta"), &["? alpha-p:? zeta-p:?"]);
        let (x, y) = locate(&b, "alpha-p:?");
        assert!(b[(x + 8, y)].modifier.contains(Modifier::DIM));
        assert_ne!(b[(x + 8, y)].fg, Color::Magenta);

        run.screen.shown(Duration::ZERO, &mut run.work);
        run.settle();
        let b = draw(run, 200, 45);
        let alpha = line(&b, "Alpha");
        holds(
            &alpha,
            &[
                "· alpha-p:! zeta-p:#aa",
                "· zeta-p:#aw",
                "· alpha-p:NMASWE zeta-p:#ad",
            ],
        );
        assert_eq!(alpha.matches("alpha-p:").count(), 2, "empty has no label");
        let (x, y) = locate(&b, "alpha-p:!");
        assert!(b[(x, y)].modifier.contains(Modifier::DIM), "the owner");
        assert_eq!(b[(x + 8, y)].fg, Color::Red);
        let (x, y) = locate(&b, "NMASWE");
        let tones: Vec<_> = (x..x + 6).map(|at| &b[(at, y)]).collect();
        assert!(!tones[0].modifier.contains(Modifier::DIM));
        assert!(tones[1].modifier.contains(Modifier::DIM));
        assert_eq!(Some(tones[2].fg), crate::dashboard::PALETTE.accent().fg);
        assert_eq!(
            [tones[3].fg, tones[4].fg, tones[5].fg],
            [Color::Green, Color::Yellow, Color::Red]
        );

        run.screen.hidden(Duration::ZERO, &mut run.work);
        let b = draw(run, 200, 45);
        let (x, y) = locate(&b, "NMASWE");
        for at in x..x + 6 {
            assert!(b[(at, y)].modifier.contains(Modifier::DIM), "prior spans");
        }
        assert_eq!(b[(x + 3, y)].fg, Color::Green);
    });
}

#[test]
fn the_legend_explains_the_marks_while_an_observer_is_declared() {
    let rig = Rig::build(&["alpha"], WORKTREE, &[]);
    scripted(&rig, named, named);
    run(&rig, |run| {
        run.open();
        run.settle();

        let b = draw(run, 80, 45);

        let all = lines(&b).join(" ");
        let words = all.split_whitespace().collect::<Vec<_>>().join(" ");
        for entry in [
            "cannot be read",
            "~ observing",
            "! observer failed",
            "? not observed",
            "… clipped",
        ] {
            assert!(words.contains(entry), "missing {entry}: {words}");
        }
    });
}
