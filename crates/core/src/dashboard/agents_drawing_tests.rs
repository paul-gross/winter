//! The agent view's first, unscrolled frame, drawn from the shared agent tables.

use std::path::Path;

use ratatui_core::backend::TestBackend;
use ratatui_core::buffer::Buffer;
use ratatui_core::style::{Color, Modifier};
use ratatui_core::terminal::Terminal;
use time::UtcOffset;

use super::*;
use crate::agent_cells::{Segment, Tables};
use crate::config_load;
use crate::dashboard::history::History;
use crate::dashboard::work::SharedPorts;
use crate::dashboard::{Clock, Notices};
use crate::files::MemoryFiles;
use crate::logging::Log;
use crate::process::ProcessEnv;
use crate::programs::{Call, Finished, RunPrograms};
use crate::services::host::MemoryHost;
use crate::trace::NoTrace;
use std::sync::{atomic::AtomicBool, mpsc};

struct NoPrograms;
impl RunPrograms for NoPrograms {
    fn run(&self, _: &Call<'_>) -> std::io::Result<Finished> {
        unreachable!()
    }
}

fn draw(tables: Tables, width: u16) -> Buffer {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
    let host = MemoryHost::default();
    let session = Session {
        init: Default::default(),
        title: "Dashboard".into(),
        launch: config_load::load(&files, Path::new("/ws")).unwrap(),
        history: History::default(),
        notices: Notices::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let mut view = AgentView {
        seen_runs: 0,
        id: 1,
        tables: Some(tables),
        error: None,
        focus: Focus::Body,
        rows: [0; 3],
        offset: [0; 3],
        scroll: [0; 3],
        top: 0,
        width: 0,
        height: 0,
        reveal: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
    terminal.draw(|frame| view.render(frame, &session)).unwrap();
    terminal.backend().buffer().clone()
}

fn line(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

fn find(buffer: &Buffer, text: &str) -> u16 {
    (0..buffer.area.height)
        .find(|&y| line(buffer, y).contains(text))
        .unwrap_or_else(|| panic!("missing {text:?}"))
}

fn fixture() -> Tables {
    let files = MemoryFiles::default()
        .with(
            "/ws/.winter/config.toml",
            b"[[standalone_repository]]\nname = 'ext'\n[agent_model_overrides]\nabsent = 'sonnet'\n",
        )
        .with("/ws/ext/winter-ext.toml", b"prefix = 'p'")
        .with(
            "/ws/ext/agents/a.md",
            b"---\nname: alpha\ndescription: d\nmodel: sonnet\n---\nbody",
        );
    let matrix = matrix::build(
        &files,
        Path::new("/ws"),
        &mut Diagnostics {
            err: &mut Vec::new(),
            log: Log::DEFAULT,
        },
    )
    .unwrap();
    let disk = agent_cells::on_disk(&files, &matrix);
    agent_cells::tables(&matrix, &disk)
}

#[test]
fn frame_draws_shared_table_rows_missing_copies_unmatched_and_legend() {
    let tables = fixture();
    let expected: Vec<(String, String)> = [
        &tables.code_defaults,
        &tables.global_overrides,
        &tables.effective,
    ]
    .into_iter()
    .flat_map(|rows| {
        rows.iter().map(|row| {
            (
                row.first.clone(),
                row.harnesses[0]
                    .iter()
                    .map(|segment| segment.text.as_str())
                    .collect(),
            )
        })
    })
    .collect();
    let buffer = draw(tables, 210);
    for (name, cell) in expected {
        assert!(
            (0..buffer.area.height).any(|y| {
                let row = line(&buffer, y);
                row.contains(&name) && row.contains(&cell)
            }),
            "row {name:?}, cell {cell:?}"
        );
    }
    let missing_y = find(&buffer, "[missing]");
    let missing = line(&buffer, missing_y);
    let missing_x = missing.find("[missing]").unwrap() as u16;
    assert_eq!(buffer[(missing_x, missing_y)].fg, Color::Yellow);
    let unmatched_y = find(&buffer, "Overrides matching no installed agent: absent");
    assert_eq!(buffer[(0, unmatched_y)].fg, Color::Yellow);
    let legend_y = buffer.area.height - 2;
    let legend = line(&buffer, legend_y);
    assert!(
        legend.starts_with(
            "Code Default  Global Override  Agent Definition  Agent Override  Inherited"
        )
    );
    assert!(buffer[(0, legend_y)].modifier.contains(Modifier::DIM));
    let cyan = legend.find("Global Override").unwrap() as u16;
    assert_eq!(buffer[(cyan, legend_y)].fg, Color::Cyan);
}

#[test]
fn wide_cells_are_sanitized_and_clipped_by_terminal_columns() {
    let mut tables = fixture();
    tables.effective[0].first = format!("{}終\u{1b}unsafe", "界".repeat(20));
    tables.effective[0].harnesses[0] = vec![Segment {
        text: format!("{}終\u{1b}unsafe", "界".repeat(30)),
        style: CellStyle::Green,
    }];
    let buffer = draw(tables, 210);
    let y = find(&buffer, "…");
    let row = line(&buffer, y);
    assert!(row.contains("…"), "{row}");
    assert!(!row.contains('\u{1b}'));
    assert!(!row.contains("unsafe"));

    let mut tables = fixture();
    tables.effective[0].first = "safe\u{1b}name".into();
    tables.effective[0].harnesses[0][0].text = "safe\u{1b}model".into();
    let buffer = draw(tables, 210);
    let y = find(&buffer, "safe^[name");
    let row = line(&buffer, y);
    assert!(row.contains("safe^[model"), "{row}");
    assert!(!row.contains('\u{1b}'));
}

#[test]
fn grapheme_fitting_preserves_columns_and_styles() {
    for text in ["👩‍💻", "🇺🇸", "e\u{301}", "✈️"] {
        let fitted = fit(vec![Span::styled(text.to_owned(), Color::Green)], 4);
        assert_eq!(fitted.iter().map(Span::width).sum::<usize>(), 4, "{text}");
        assert_eq!(fitted[0].content, text);
        assert_eq!(fitted[0].style.fg, Some(Color::Green));
        let clipped = fit(vec![Span::raw(format!("{text}abc"))], 2);
        assert_eq!(clipped.iter().map(Span::width).sum::<usize>(), 2, "{text}");
        assert!(clipped.iter().any(|span| span.content == "…"));
    }
    assert_eq!(
        fit(vec![Span::raw("x")], 0)
            .iter()
            .map(Span::width)
            .sum::<usize>(),
        0
    );
}

#[test]
fn horizontal_scroll_clips_wide_glyph_at_column_and_keeps_styles() {
    let source = Line::from(vec![
        Span::styled("A界B", Color::Green),
        Span::styled("C", Color::Cyan),
    ])
    .style(Style::default().add_modifier(Modifier::REVERSED));
    for (offset, expected) in [(1, ["界", " ", "B", "C"]), (2, [" ", "B", "C", " "])] {
        let mut terminal = Terminal::new(TestBackend::new(4, 1)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new(scroll_line(source.clone(), offset)),
                    frame.area(),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        for (x, symbol) in expected.into_iter().enumerate() {
            assert_eq!(buffer[(x as u16, 0)].symbol(), symbol);
        }
        let cyan_x = if offset == 1 { 3 } else { 2 };
        assert_eq!(buffer[(0, 0)].fg, Color::Green);
        assert_eq!(buffer[(cyan_x, 0)].fg, Color::Cyan);
        assert!(buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
    }
}

#[test]
fn agent_view_scrolls_wide_row_and_header_in_columns() {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
    let host = MemoryHost::default();
    let session = Session {
        init: Default::default(),
        title: "test".into(),
        launch: config_load::load(&files, Path::new("/ws")).unwrap(),
        history: History::default(),
        notices: Notices::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let mut tables = fixture();
    tables.code_defaults[0].first = "界B".into();
    tables.code_defaults[0].harnesses[0] = vec![Segment {
        text: "model".into(),
        style: CellStyle::Green,
    }];
    let mut view = AgentView {
        seen_runs: 0,
        id: 1,
        tables: Some(tables),
        error: None,
        focus: Focus::Body,
        rows: [0; 3],
        offset: [2, 0, 0],
        scroll: [0; 3],
        top: 0,
        width: 80,
        height: 37,
        reveal: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    terminal.draw(|frame| view.render(frame, &session)).unwrap();
    let buffer = terminal.backend().buffer();
    let header = find(buffer, "claude");
    let row = header + 1;
    assert_eq!(buffer[(0, row)].symbol(), " ");
    assert_eq!(buffer[(1, row)].symbol(), "B");
    assert_eq!(buffer[(49, header)].symbol(), "c");
    assert_eq!(buffer[(49, row)].symbol(), "m");
    assert_eq!(buffer[(49, row)].fg, Color::Green);
}

#[test]
fn every_harness_column_matches_shared_rows() {
    let tables = fixture();
    let buffer = draw(fixture(), 210);
    for (title, rows) in [
        ("Code defaults", &tables.code_defaults),
        ("Global overrides", &tables.global_overrides),
        ("Effective matrix", &tables.effective),
    ] {
        let start = find(&buffer, title) + 2;
        for (index, row) in rows.iter().enumerate() {
            let y = start + index as u16;
            assert!(line(&buffer, y).trim_start().starts_with(&row.first));
            for (x, segments) in [51, 101, 151].into_iter().zip(&row.harnesses) {
                let expected: String = segments.iter().map(|s| s.text.as_str()).collect();
                let actual: String = (x..x + 48).map(|col| buffer[(col, y)].symbol()).collect();
                assert!(
                    actual.starts_with(&expected),
                    "{title} {}: {actual:?} != {expected:?}",
                    row.first
                );
            }
        }
    }
}

#[test]
fn navigation_focus_and_viewport_rules() {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
    let host = MemoryHost::default();
    let env = ProcessEnv::from_vars([]);
    let mut session = Session {
        init: Default::default(),
        title: "test".into(),
        launch: config_load::load(&files, Path::new("/ws")).unwrap(),
        history: History::default(),
        notices: Notices::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let rows = |n| {
        (0..n)
            .map(|_| Row {
                first: "row".into(),
                middle: String::new(),
                harnesses: Default::default(),
            })
            .collect()
    };
    let tables = Tables {
        code_defaults: rows(4),
        global_overrides: rows(2),
        effective: rows(3),
        unmatched: vec!["missing".into()],
    };
    let mut view = AgentView {
        seen_runs: 0,
        id: 1,
        tables: Some(tables),
        error: None,
        focus: Focus::Body,
        rows: [0; 3],
        offset: [0; 3],
        scroll: [0; 3],
        top: 0,
        width: 80,
        height: 5,
        reveal: false,
    };
    let stop = AtomicBool::new(false);
    let writer = crate::files::MemoryTree::default();
    std::thread::scope(|scope| {
        let (sender, _) = mpsc::channel();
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
                host: &host,
                start: Path::new("/ws"),
                env: &env,
                log: Log::DEFAULT,
            },
        );
        let key = |code| Key {
            code,
            modifiers: Modifiers::default(),
        };
        let ctrl = |code| Key {
            code,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        };
        let send =
            |view: &mut AgentView, session: &mut Session<'_>, work: &mut Work<'_, '_>, key| {
                assert!(view.takes(key));
                assert!(matches!(
                    view.on_key(key, session, work),
                    Some(Transition::Stay)
                ));
            };
        assert!(!view.takes(key(KeyCode::Char('j'))));
        send(&mut view, &mut session, &mut work, key(KeyCode::End));
        assert_eq!(view.top, view.content_height() - view.height);
        send(&mut view, &mut session, &mut work, key(KeyCode::Tab));
        assert_eq!(view.focus, Focus::Table(TableId::CodeDefaults));
        send(&mut view, &mut session, &mut work, ctrl(KeyCode::End));
        send(&mut view, &mut session, &mut work, key(KeyCode::Char('j')));
        assert_eq!(
            (view.focus, view.rows[1]),
            (Focus::Table(TableId::GlobalOverrides), 0)
        );
        send(&mut view, &mut session, &mut work, ctrl(KeyCode::End));
        send(&mut view, &mut session, &mut work, key(KeyCode::Down));
        assert_eq!(
            (view.focus, view.rows[2]),
            (Focus::Table(TableId::Effective), 0)
        );
        send(&mut view, &mut session, &mut work, key(KeyCode::Char('k')));
        assert_eq!(
            (view.focus, view.rows[1]),
            (Focus::Table(TableId::GlobalOverrides), 1)
        );
        send(&mut view, &mut session, &mut work, key(KeyCode::Char('l')));
        assert_eq!(view.offset[1], 1);
        send(&mut view, &mut session, &mut work, ctrl(KeyCode::PageDown));
        assert_eq!(view.offset[1], 81);
        send(&mut view, &mut session, &mut work, key(KeyCode::End));
        assert_eq!(view.offset[1], 120);
        send(&mut view, &mut session, &mut work, key(KeyCode::Home));
        assert_eq!(view.offset[1], 0);
        view.after_load();
        assert_eq!(
            (view.focus, view.rows),
            (Focus::Table(TableId::GlobalOverrides), [0, 1, 0])
        );
        view.tables.as_mut().unwrap().global_overrides.truncate(1);
        view.after_load();
        assert_eq!(view.rows[1], 0);
        view.width = 210;
        assert!(!view.takes(key(KeyCode::Char('l'))));
        assert!(view.takes(key(KeyCode::End)));
        view.focus = Focus::Body;
        view.rows = [3, 1, 2];
        view.after_load();
        assert_eq!(
            (view.focus, view.rows),
            (Focus::Table(TableId::CodeDefaults), [0, 0, 0])
        );
        let shifted_tab = Key {
            code: KeyCode::Tab,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        };
        send(&mut view, &mut session, &mut work, shifted_tab);
        assert_eq!(view.focus, Focus::Body);
        send(&mut view, &mut session, &mut work, key(KeyCode::BackTab));
        assert_eq!(view.focus, Focus::Table(TableId::Effective));
        view.rows[2] = 2;
        view.offset[2] = 120;
        view.reveal = true;
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| view.render(frame, &session)).unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.modifier.contains(Modifier::REVERSED))
        );
        let mut terminal = Terminal::new(TestBackend::new(210, 12)).unwrap();
        terminal.draw(|frame| view.render(frame, &session)).unwrap();
        assert_eq!(view.offset[2], 0);
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.modifier.contains(Modifier::REVERSED))
        );
        for focus in [
            Focus::Body,
            Focus::Table(TableId::CodeDefaults),
            Focus::Table(TableId::GlobalOverrides),
            Focus::Table(TableId::Effective),
        ] {
            view.focus = focus;
            for code in [KeyCode::Char('x'), KeyCode::Esc] {
                assert!(!view.takes(key(code)));
                assert!(view.on_key(key(code), &mut session, &mut work).is_none());
            }
        }
        // Tab includes empty tables and wraps in both directions.
        view.focus = Focus::Body;
        view.tables.as_mut().unwrap().global_overrides.clear();
        for expected in [
            Focus::Table(TableId::CodeDefaults),
            Focus::Table(TableId::GlobalOverrides),
            Focus::Table(TableId::Effective),
            Focus::Body,
        ] {
            send(&mut view, &mut session, &mut work, key(KeyCode::Tab));
            assert_eq!(view.focus, expected);
        }
        for expected in [
            Focus::Table(TableId::Effective),
            Focus::Table(TableId::GlobalOverrides),
            Focus::Table(TableId::CodeDefaults),
            Focus::Body,
        ] {
            send(&mut view, &mut session, &mut work, key(KeyCode::BackTab));
            assert_eq!(view.focus, expected);
        }
        view.height = 3;
        view.focus = Focus::Table(TableId::CodeDefaults);
        view.rows[0] = 3;
        send(&mut view, &mut session, &mut work, key(KeyCode::Char('j')));
        assert_eq!(view.focus, Focus::Table(TableId::Effective));
        assert_eq!(view.rows[2], 0);
        send(&mut view, &mut session, &mut work, key(KeyCode::Char('k')));
        assert_eq!(
            (view.focus, view.rows[0]),
            (Focus::Table(TableId::CodeDefaults), 3)
        );
        send(&mut view, &mut session, &mut work, ctrl(KeyCode::Home));
        send(&mut view, &mut session, &mut work, key(KeyCode::PageDown));
        assert_eq!((view.rows[0], view.scroll[0]), (2, 1));
        send(&mut view, &mut session, &mut work, key(KeyCode::PageDown));
        assert_eq!((view.rows[0], view.scroll[0]), (3, 2));
        send(&mut view, &mut session, &mut work, key(KeyCode::PageUp));
        assert_eq!((view.rows[0], view.scroll[0]), (1, 1));
        send(&mut view, &mut session, &mut work, key(KeyCode::Enter));
        assert_eq!(view.rows[0], 1);
        view.focus = Focus::Table(TableId::GlobalOverrides);
        for code in [KeyCode::PageDown, KeyCode::PageUp] {
            send(&mut view, &mut session, &mut work, key(code));
            assert_eq!(view.rows[1], 0);
        }
        for code in [KeyCode::Home, KeyCode::End] {
            send(&mut view, &mut session, &mut work, ctrl(code));
            assert_eq!(view.rows[1], 0);
        }
        view.focus = Focus::Table(TableId::Effective);
        send(&mut view, &mut session, &mut work, ctrl(KeyCode::End));
        send(&mut view, &mut session, &mut work, key(KeyCode::Char('j')));
        assert_eq!(
            (view.focus, view.rows[2]),
            (Focus::Table(TableId::Effective), 2)
        );

        for width in [80, 210] {
            view.width = width;
            for code in [
                KeyCode::Char('h'),
                KeyCode::Char('l'),
                KeyCode::Left,
                KeyCode::Right,
            ] {
                let taken = width < 200;
                assert_eq!(view.takes(key(code)), taken);
                assert_eq!(
                    view.on_key(key(code), &mut session, &mut work).is_some(),
                    taken
                );
            }
            for code in [KeyCode::PageUp, KeyCode::PageDown] {
                let taken = width < 200;
                assert_eq!(view.takes(ctrl(code)), taken);
                assert_eq!(
                    view.on_key(ctrl(code), &mut session, &mut work).is_some(),
                    taken
                );
            }
            for code in [KeyCode::Home, KeyCode::End] {
                send(&mut view, &mut session, &mut work, key(code));
            }
        }
        view.focus = Focus::Body;
        view.height = 3;
        view.top = 0;
        for (code, expected) in [
            (KeyCode::Down, 1),
            (KeyCode::PageDown, 4),
            (KeyCode::End, view.content_height() - view.height),
            (KeyCode::Up, view.content_height() - view.height - 1),
            (KeyCode::PageUp, view.content_height() - view.height - 4),
            (KeyCode::Home, 0),
        ] {
            send(&mut view, &mut session, &mut work, key(code));
            assert_eq!(view.top, expected);
        }
        assert_eq!(view.top, 0);
        for code in [
            KeyCode::Char('h'),
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Enter,
        ] {
            assert!(!view.takes(key(code)));
            assert!(view.on_key(key(code), &mut session, &mut work).is_none());
        }
        view.height = 100;
        for code in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Home,
            KeyCode::End,
        ] {
            assert!(!view.takes(key(code)));
            assert!(view.on_key(key(code), &mut session, &mut work).is_none());
        }
        view.focus = Focus::Table(TableId::CodeDefaults);
        view.top = 0;
        view.offset[0] = 0;
        view.reveal = true;
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        terminal.draw(|frame| view.render(frame, &session)).unwrap();
        assert!((1..6).any(|y| line(terminal.backend().buffer(), y).contains("tier")));
        assert!((1..6).any(|y| line(terminal.backend().buffer(), y).contains("row")));
        view.offset[0] = 27;
        terminal.draw(|frame| view.render(frame, &session)).unwrap();
        assert!(!(1..6).any(|y| line(terminal.backend().buffer(), y).contains("tier")));
        assert!(!(1..6).any(|y| line(terminal.backend().buffer(), y).contains("row")));
        view.focus = Focus::Table(TableId::Effective);
        view.top = 0;
        view.reveal = true;
        terminal.draw(|frame| view.render(frame, &session)).unwrap();
        assert!(view.top > 0);
        assert!(view.table_start(2) >= view.top);
        assert!(view.table_start(2) + view.table_height(2) <= view.top + view.height);
    });
}

#[test]
fn default_keymap_preserves_agent_view_footer() {
    use crate::dashboard::keys::KeyDispatch;
    let screen = AgentView {
        id: 1,
        tables: None,
        error: None,
        focus: Focus::Body,
        rows: [0; 3],
        offset: [0; 3],
        scroll: [0; 3],
        top: 0,
        width: 0,
        height: 0,
        reveal: false,
        seen_runs: 0,
    };
    let map = crate::dashboard::default_test_keymap();
    assert_eq!(
        crate::dashboard::footer(&screen, &map.natives(screen.kind())),
        [
            ("q".into(), "Back"),
            ("r".into(), "Refresh"),
            ("i".into(), "ws init")
        ]
    );
}
