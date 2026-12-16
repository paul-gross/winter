use super::*;
use crate::config_load;
use crate::dashboard::history::History;
use crate::dashboard::{Clock, Notices};
use crate::files::MemoryFiles;
use crate::services::host::MemoryHost;
use ratatui_core::backend::TestBackend;
use ratatui_core::terminal::Terminal;
use std::path::Path;
use time::UtcOffset;

#[test]
fn project_columns_fit_full_name_and_source_mark_in_every_layout() {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
    let workspace = Arc::new(config_load::load(&files, Path::new("/ws")).unwrap());
    let project = Project {
        name: "a-project-name-longer-than-forty-terminal-cells".into(),
        pinned: false,
        source: Read::Unreadable,
    };
    let expected = project_label(&project).width();
    let overview = Overview {
        workspace,
        config_failure: None,
        table: vec![],
        projects: vec![project],
        environments: vec![Environment {
            name: "alpha".into(),
            state: EnvState::Unreadable,
        }],
        auto: DashboardLayout::ReposAsRows,
        failures: vec![],
    };
    for (layout, column) in [
        (DashboardLayout::ReposAsRows, 0),
        (DashboardLayout::ReposAsColumns, 1),
        (DashboardLayout::List, 1),
    ] {
        let observers = Observers::new(1, &crate::dashboard::plugins::PluginRegistry::empty());
        let (_, _, widths) = grid_data(&overview, layout, &Default::default(), &observers);
        assert!(usize::from(widths[column]) >= expected + 2);
    }
}

#[test]
fn long_project_and_mark_render_in_all_layouts() {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
    let workspace = config_load::load(&files, Path::new("/ws")).unwrap();
    let host = MemoryHost::default();
    let session = Session {
        badges: Default::default(),
        init: Default::default(),
        title: "Dashboard".into(),
        launch: workspace.clone(),
        history: History::default(),
        notices: Notices::default(),
        plugins: crate::dashboard::plugins::PluginRegistry::empty(),
        plugin_bindings: Default::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let name = "a-project-name-longer-than-forty-terminal-cells";
    for layout in [
        DashboardLayout::ReposAsRows,
        DashboardLayout::ReposAsColumns,
        DashboardLayout::List,
    ] {
        let mut screen = WorkspaceScreen::new(&session);
        screen.chosen = layout;
        screen.view = View::Shown {
            overview: Overview {
                workspace: Arc::new(workspace.clone()),
                config_failure: None,
                table: vec![],
                projects: vec![Project {
                    name: name.into(),
                    pinned: false,
                    source: Read::Unreadable,
                }],
                environments: vec![Environment {
                    name: "alpha".into(),
                    state: EnvState::Unreadable,
                }],
                auto: layout,
                failures: vec![],
            },
            stale: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(160, 35)).unwrap();
        terminal
            .draw(|frame| screen.render(frame, &session))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let lines: Vec<String> = (0..35)
            .map(|y| (0..160).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        assert!(
            lines.iter().any(|line| line.contains(&format!("{name} ?"))),
            "{layout:?}: {lines:?}"
        );
    }
}

#[test]
fn wide_branch_clipped_at_right_edge_does_not_reach_next_row() {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
    let workspace = config_load::load(&files, Path::new("/ws")).unwrap();
    let host = MemoryHost::default();
    let session = Session {
        badges: Default::default(),
        init: Default::default(),
        title: "Dashboard".into(),
        launch: workspace.clone(),
        history: History::default(),
        notices: Notices::default(),
        plugins: crate::dashboard::plugins::PluginRegistry::empty(),
        plugin_bindings: Default::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let mut screen = WorkspaceScreen::new(&session);
    screen.chosen = DashboardLayout::ReposAsRows;
    screen.view = View::Shown {
        overview: Overview {
            workspace: Arc::new(workspace),
            config_failure: None,
            table: vec![],
            projects: vec![Project {
                name: "project".into(),
                pinned: true,
                source: Read::Absent,
            }],
            environments: vec![Environment {
                name: "alpha".into(),
                state: EnvState::Read {
                    cells: vec![Read::Absent],
                    following: Following {
                        branch: Some("界".into()),
                        others: 0,
                    },
                },
            }],
            auto: DashboardLayout::ReposAsRows,
            failures: vec![],
        },
        stale: None,
    };
    let mut terminal = Terminal::new(TestBackend::new(42, 35)).unwrap();
    terminal
        .draw(|frame| screen.render(frame, &session))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let project_row = (0..35)
        .find(|&y| {
            (0..42)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains("project")
        })
        .unwrap();
    assert_eq!(buffer[(41, project_row - 1)].symbol(), " ");
    assert!((0..6).any(|x| buffer[(x, project_row)].symbol().starts_with('📌')));
    assert!(
        (0..42)
            .map(|x| buffer[(x, project_row)].symbol())
            .collect::<String>()
            .contains("project")
    );
    if let View::Shown { overview, .. } = &mut screen.view {
        for name in ["beta", "gamma"] {
            overview.environments.push(Environment {
                name: name.into(),
                state: EnvState::Unreadable,
            });
        }
    }
    screen.grid_start = 42;
    terminal
        .draw(|frame| screen.render(frame, &session))
        .unwrap();
    assert_eq!(
        terminal.backend().buffer()[(0, project_row - 1)].symbol(),
        " "
    );
}

#[test]
fn an_identical_overview_refresh_keeps_a_held_plugin_key_and_a_changed_one_drops_it() {
    use crate::dashboard::detail::TableTarget;
    use crate::dashboard::keymap::held_y_after;
    use crate::dashboard::keys::{Fed, PluginHandle};
    use collect::TableRow;

    let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
    let workspace = config_load::load(&files, Path::new("/ws")).unwrap();
    let host = MemoryHost::default();
    let session = Session {
        badges: Default::default(),
        init: Default::default(),
        title: "Dashboard".into(),
        launch: workspace.clone(),
        history: History::default(),
        notices: Notices::default(),
        plugins: crate::dashboard::plugins::PluginRegistry::empty(),
        plugin_bindings: Default::default(),
        clock: Clock::new(&host, UtcOffset::UTC),
    };
    let snapshot = |state: Read<collect::CheckoutRead>| Overview {
        workspace: Arc::new(workspace.clone()),
        config_failure: None,
        table: vec![TableRow {
            name: "ws".into(),
            kind: TableTarget::Root,
            state,
        }],
        projects: vec![],
        environments: vec![],
        auto: DashboardLayout::ReposAsRows,
        failures: vec![],
    };
    let mut screen = WorkspaceScreen::new(&session);
    screen.show(snapshot(Read::Absent));
    assert_eq!(
        held_y_after(&mut screen, |screen| screen.show(snapshot(Read::Absent))),
        [Fed::Plugin(PluginHandle(0))]
    );
    assert!(
        held_y_after(&mut screen, |screen| screen
            .show(snapshot(Read::Unreadable)))
        .is_empty()
    );
}
