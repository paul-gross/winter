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
use crate::dashboard::{Clock, Notices};
use crate::files::MemoryFiles;
use crate::logging::Log;
use crate::services::host::MemoryHost;

fn draw(tables: Tables, width: u16) -> Buffer {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
    let host = MemoryHost::default();
    let session = Session {
        title: "Dashboard".into(),
        launch: config_load::load(&files, Path::new("/ws")).unwrap(),
        history: History::default(),
        notices: Notices::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let mut view = AgentView {
        id: 1,
        tables: Some(tables),
        error: None,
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
