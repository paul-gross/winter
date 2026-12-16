//! Navigation through the actual screen, worker and rendered cells.
//!
//! Registered as a child of `workspace_tests` to share its in-memory rig.

use super::*;
use crate::dashboard::keys::Fed;

fn selected(buffer: &Buffer, text: &str) -> bool {
    let area = buffer.area;
    let len = text.chars().count() as u16;
    (0..area.height).any(|y| {
        (0..area.width.saturating_sub(len)).any(|x| {
            let actual: String = (0..len).map(|dx| buffer[(x + dx, y)].symbol()).collect();
            actual == text && buffer[(x, y)].bg == crate::dashboard::PALETTE.selection
        })
    })
}

fn selected_grid_cell(buffer: &Buffer, row: &str, column: &str) -> bool {
    let find = |text: &str| {
        let len = text.chars().count() as u16;
        (0..buffer.area.height).find_map(|y| {
            (0..=buffer.area.width.saturating_sub(len)).find_map(|x| {
                let actual: String = (0..len).map(|dx| buffer[(x + dx, y)].symbol()).collect();
                (actual == text).then_some((x, y))
            })
        })
    };
    let (x, _) = find(column).expect("grid column header");
    let (_, y) = find(row).expect("grid row label");
    buffer[(x, y)].bg == crate::dashboard::PALETTE.selection
}

fn selected_list_row(buffer: &Buffer, project: &str, occurrence: usize) -> bool {
    let rows: Vec<_> = (0..buffer.area.height)
        .filter(|&y| {
            let line: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            line.contains(project)
        })
        .collect();
    rows.get(occurrence).is_some_and(|&y| {
        (0..buffer.area.width).any(|x| {
            buffer[(x, y)].symbol() == "·"
                && buffer[(x, y)].bg == crate::dashboard::PALETTE.selection
        })
    })
}

fn dispatch(run: &mut Run<'_, '_>, key: Key) -> Option<Transition> {
    let mut keys = crate::dashboard::default_test_keymap();
    let events = keys.feed(ScreenKind::Workspace, key, Duration::ZERO);
    for event in events {
        match event {
            Fed::Action(action) => {
                if run.screen.handles(action) {
                    return Some(
                        run.screen
                            .on_action(action, &mut run.session, &mut run.work),
                    );
                }
            }
            Fed::Restart | Fed::Plugin(_) => {}
            Fed::Key { key, native } => {
                if let Some(result) = run.key(key) {
                    return Some(result);
                }
                if let Some(action) = native.filter(|a| run.screen.handles(*a)) {
                    return Some(
                        run.screen
                            .on_action(action, &mut run.session, &mut run.work),
                    );
                }
            }
        }
    }
    None
}

#[test]
fn default_dispatch_jumps_and_focus_handoff_preserve_both_cursors() {
    let rig = Rig::new("repos-as-rows");
    rig.files.put(CONFIG, format!("env_aliases = [\"alpha\", \"beta\"]\n{PROJECTS}\n[[standalone_repository]]\nname = \"one\"\n[[standalone_repository]]\nname = \"two\"\n[tui.dashboard]\nlayout = \"repos-as-rows\"\n").as_bytes());
    run(&rig, |run| {
        assert!(matches!(
            dispatch(run, ctrl(KeyCode::Char('j'))),
            Some(Transition::Stay)
        ));
        run.open();
        assert!(selected(&run.buffer(), "ws"));
        run.key(key(KeyCode::Down));
        assert!(selected(&run.buffer(), "one"));
        assert!(matches!(
            dispatch(run, ctrl(KeyCode::Char('j'))),
            Some(Transition::Stay)
        ));
        run.key(key(KeyCode::Down));
        run.key(key(KeyCode::Right));
        assert!(selected(&run.buffer(), "·"));
        assert!(matches!(
            dispatch(run, ctrl(KeyCode::Char('k'))),
            Some(Transition::Stay)
        ));
        assert!(selected(&run.buffer(), "one"));
        run.key(ctrl(KeyCode::End));
        run.key(key(KeyCode::Down));
        run.key(key(KeyCode::Up));
        run.key(key(KeyCode::Up));
        assert!(selected(&run.buffer(), "two"));
        assert!(matches!(
            run.action("workspace.open_agent_matrix"),
            Transition::Select(crate::dashboard::Tab::Agents)
        ));
        assert!(matches!(
            dispatch(run, key(KeyCode::Char('t'))),
            Some(Transition::Stay)
        ));
        assert!(matches!(
            dispatch(run, key(KeyCode::Char('q'))),
            Some(Transition::Quit)
        ));
    });
}

#[test]
fn cycle_preserves_selection_and_configuration() {
    use crate::files::ReadFiles;
    let rig = Rig::new("auto");
    run(&rig, |run| {
        run.open();
        let config = rig.files.read(Path::new(CONFIG)).unwrap();
        let state = rig.files.read(Path::new(STATE)).unwrap();
        let writes = rig.files.writes();
        run.action("workspace.jump_next");
        // Auto resolves to rows in this fixture.
        run.key(key(KeyCode::Down));
        run.key(key(KeyCode::Right));
        run.key(key(KeyCode::Right));
        assert!(selected_grid_cell(&run.buffer(), "web", "Beta"));
        for (label, row, column) in [
            ("repos-as-columns", "Beta", "web"),
            ("repos-as-rows", "web", "Beta"),
        ] {
            assert!(matches!(
                dispatch(run, key(KeyCode::Char('t'))),
                Some(Transition::Stay)
            ));
            assert!(run.draw().contains(label));
            assert!(selected_grid_cell(&run.buffer(), row, column));
        }
        dispatch(run, key(KeyCode::Char('t')));
        let buffer = run.buffer();
        assert!(run.draw().contains("Feature Repositories — list"));
        assert!(selected_list_row(&buffer, "web", 1));
        dispatch(run, key(KeyCode::Char('t')));
        assert!(run.draw().contains("auto→"));
        assert!(selected_grid_cell(&run.buffer(), "web", "Beta"));
        assert_eq!(
            rig.files.writes(),
            writes,
            "cycling must not write any file"
        );
        assert_eq!(rig.files.read(Path::new(CONFIG)).unwrap(), config);
        assert_eq!(rig.files.read(Path::new(STATE)).unwrap(), state);
        assert_eq!(
            rig.session().launch.config.dashboard_layout,
            crate::config_model::DashboardLayout::Auto
        );
    });
}

#[test]
fn cycle_from_labels_and_during_loading() {
    for (layout, row, column) in [
        ("repos-as-columns", "api", "Beta"),
        ("repos-as-rows", "web", "Git status"),
    ] {
        let rig = Rig::new(layout);
        run(&rig, |run| {
            run.open();
            run.action("workspace.jump_next");
            run.key(key(KeyCode::Down));
            dispatch(run, key(KeyCode::Char('t')));
            let buffer = run.buffer();
            if layout == "repos-as-rows" {
                assert!(selected_list_row(&buffer, row, 0));
            } else {
                assert!(selected_grid_cell(&buffer, row, column));
            }
        });
    }
    let rig = Rig::new("auto");
    run(&rig, |run| {
        assert!(matches!(
            dispatch(run, key(KeyCode::Char('t'))),
            Some(Transition::Stay)
        ));
        run.open();
        assert!(
            run.draw()
                .contains("Feature Repositories — repos-as-columns")
        );
    });
}

#[test]
fn refresh_keeps_then_clamps_coordinates_in_both_tables() {
    let rig = Rig::new("repos-as-rows");
    rig.files.put(CONFIG, format!("env_aliases = [\"alpha\", \"beta\"]\n{PROJECTS}\n[[standalone_repository]]\nname = \"one\"\n[[standalone_repository]]\nname = \"two\"\n[tui.dashboard]\nlayout = \"repos-as-rows\"\n").as_bytes());
    run(&rig, |run| {
        run.open();
        run.key(ctrl(KeyCode::End));
        run.action("workspace.jump_next");
        run.key(ctrl(KeyCode::End));
        run.key(key(KeyCode::End));
        assert!(selected_grid_cell(&run.buffer(), "docs", "Beta"));
        run.action("workspace.refresh");
        assert!(run.next().0);
        assert!(selected_grid_cell(&run.buffer(), "docs", "Beta"));
        run.action("workspace.jump_prev");
        assert!(selected(&run.buffer(), "two"));
        run.action("workspace.jump_next");

        rig.files.put(CONFIG, b"env_aliases = [\"alpha\"]\nmain_branch = \"main\"\n[[project_repository]]\nname = \"api\"\n[tui.dashboard]\nlayout = \"repos-as-rows\"\n");
        run.action("workspace.refresh");
        assert!(run.next().0);
        let buffer = run.buffer();
        assert!(selected_grid_cell(&buffer, "api", "Beta"));
        run.action("workspace.jump_prev");
        // The workspace root is the only remaining standalone row in this fixture.
        assert!(selected(&run.buffer(), "ws"));
    });
}

#[test]
fn refresh_clamps_grid_column_when_projects_shrink() {
    let rig = Rig::new("repos-as-columns");
    run(&rig, |run| {
        run.open();
        run.action("workspace.jump_next");
        run.key(ctrl(KeyCode::End));
        run.key(key(KeyCode::End));
        assert!(selected_grid_cell(&run.buffer(), "Beta", "docs"));
        run.action("workspace.refresh");
        assert!(run.next().0);
        assert!(selected_grid_cell(&run.buffer(), "Beta", "docs"));
        rig.files.put(CONFIG, b"main_branch = \"main\"\n[[project_repository]]\nname = \"api\"\n[tui.dashboard]\nlayout = \"repos-as-columns\"\n");
        run.action("workspace.refresh");
        assert!(run.next().0);
        assert!(selected_grid_cell(&run.buffer(), "Beta", "api"));
    });
}

#[test]
fn table_and_grid_scroll_to_selected_rows_and_columns() {
    let rig = Rig::new("repos-as-rows");
    let mut config = String::from("env_aliases = [\"alpha\", \"beta\"]\nmain_branch = \"main\"\n");
    for i in 0..20 {
        config.push_str(&format!("[[standalone_repository]]\nname = \"s{i:02}\"\n"));
        config.push_str(&format!("[[project_repository]]\nname = \"p{i:02}\"\n"));
    }
    config.push_str("[tui.dashboard]\nlayout = \"repos-as-rows\"\n");
    rig.files.put(CONFIG, config.as_bytes());
    rig.files.put("/ws/alpha/p00/.git", b"gitdir: /elsewhere\n");
    run(&rig, |run| {
        run.open();
        let mut terminal = Terminal::new(TestBackend::new(80, 35)).unwrap();
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        run.key(ctrl(KeyCode::End));
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        assert!(selected(terminal.backend().buffer(), "s19"));
        run.key(key(KeyCode::PageUp));
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        // At 80x35 the table shows 11 data rows.
        assert!(selected(terminal.backend().buffer(), "s08"));
        run.key(key(KeyCode::PageDown));
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        assert!(selected(terminal.backend().buffer(), "s19"));
        run.key(key(KeyCode::End));
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        let text = format!("{:?}", terminal.backend().buffer());
        assert!(text.contains("Latest Commit"), "{text}");
        run.key(key(KeyCode::Home));
        run.action("workspace.jump_next");
        run.key(ctrl(KeyCode::End));
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        assert!(selected(terminal.backend().buffer(), "p19"));
        run.key(key(KeyCode::PageUp));
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        // At 80x35 the grid shows 8 data rows below its two-line header.
        assert!(
            (0..19).any(|index| selected(terminal.backend().buffer(), &format!("p{index:02}")))
        );
        run.key(key(KeyCode::PageDown));
        terminal
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        assert!(selected(terminal.backend().buffer(), "p19"));
    });
}

#[test]
fn grid_scrolls_to_an_offscreen_column_and_back_to_the_label() {
    let rig = Rig::new("repos-as-columns");
    rig.files.put(
        CONFIG,
        format!(
            "env_aliases = [\"alpha\", \"beta\"]\n{PROJECTS}\n[tui.dashboard]\nlayout = \"repos-as-columns\"\n"
        )
        .as_bytes(),
    );
    run(&rig, |run| {
        run.open();
        let mut terminal = Terminal::new(TestBackend::new(45, 45)).unwrap();
        run.action("workspace.jump_next");
        terminal
            .draw(|f| run.screen.render(f, &run.session))
            .unwrap();
        assert!(selected(terminal.backend().buffer(), "Alpha"));
        let initial = format!("{:?}", terminal.backend().buffer());
        assert!(!initial.contains("docs"), "{initial}");

        run.key(key(KeyCode::End));
        terminal
            .draw(|f| run.screen.render(f, &run.session))
            .unwrap();
        let right = terminal.backend().buffer();
        let text = format!("{right:?}");
        assert!(text.contains("docs"), "{text}");
        assert!(selected(right, "·"), "{text}");
        assert!(!text.contains("Environment"), "{text}");

        run.key(key(KeyCode::Home));
        terminal
            .draw(|f| run.screen.render(f, &run.session))
            .unwrap();
        let left = terminal.backend().buffer();
        let text = format!("{left:?}");
        assert!(text.contains("Environment"), "{text}");
        assert!(selected(left, "Alpha"), "{text}");
        assert!(!text.contains("docs"), "{text}");
    });
}

#[test]
fn arrow_keys_cross_oversized_grid_columns() {
    let name = "a-project-name-longer-than-forty-terminal-cells";
    for layout in ["repos-as-rows", "repos-as-columns"] {
        let rig = Rig::new(layout);
        rig.files.put(
            CONFIG,
            format!(
                "main_branch = \"main\"\n[[project_repository]]\nname = \"{name}\"\n[tui.dashboard]\nlayout = \"{layout}\"\n"
            )
            .as_bytes(),
        );
        rig.files
            .put(&format!("/ws/alpha/{name}/.git"), b"gitdir: /elsewhere\n");
        run(&rig, |run| {
            run.open();
            run.action("workspace.jump_next");
            let mut terminal = Terminal::new(TestBackend::new(30, 45)).unwrap();
            terminal
                .draw(|f| run.screen.render(f, &run.session))
                .unwrap();
            run.key(key(KeyCode::Right));
            terminal
                .draw(|f| run.screen.render(f, &run.session))
                .unwrap();
            assert!(
                selected(terminal.backend().buffer(), "·"),
                "{layout}: Right"
            );
            run.key(key(KeyCode::Left));
            terminal
                .draw(|f| run.screen.render(f, &run.session))
                .unwrap();
            let label = if layout == "repos-as-rows" {
                "a-project"
            } else {
                "Alpha"
            };
            assert!(
                selected(terminal.backend().buffer(), label),
                "{layout}: Left"
            );
            run.key(key(KeyCode::Char('l')));
            terminal
                .draw(|f| run.screen.render(f, &run.session))
                .unwrap();
            assert!(selected(terminal.backend().buffer(), "·"), "{layout}: l");
            run.key(key(KeyCode::Char('h')));
            terminal
                .draw(|f| run.screen.render(f, &run.session))
                .unwrap();
            assert!(selected(terminal.backend().buffer(), label), "{layout}: h");
        });
    }
}

#[test]
fn grid_column_stays_in_place_on_idle_redraw() {
    let rig = Rig::new("repos-as-columns");
    run(&rig, |run| {
        run.open();
        let mut terminal = Terminal::new(TestBackend::new(45, 45)).unwrap();
        run.action("workspace.jump_next");
        terminal
            .draw(|f| run.screen.render(f, &run.session))
            .unwrap();
        run.key(key(KeyCode::End));
        terminal
            .draw(|f| run.screen.render(f, &run.session))
            .unwrap();
        let first = terminal.backend().buffer().clone();
        terminal
            .draw(|f| run.screen.render(f, &run.session))
            .unwrap();
        let second = terminal.backend().buffer().clone();
        let position = |b: &Buffer| {
            (0..b.area.height)
                .find_map(|y| {
                    (0..=b.area.width.saturating_sub(4)).find_map(|x| {
                        let text: String = (0..4).map(|dx| b[(x + dx, y)].symbol()).collect();
                        (text == "docs").then_some((x, y))
                    })
                })
                .expect("docs header visible")
        };
        assert_eq!(position(&first), position(&second));
    });
}

#[test]
fn table_end_scrolls_only_when_columns_do_not_fit() {
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        run.open();
        let mut wide = Terminal::new(TestBackend::new(160, 45)).unwrap();
        wide.draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        run.key(key(KeyCode::End));
        run.key(key(KeyCode::Right));
        wide.draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        let header: String = (0..160)
            .map(|x| wide.backend().buffer()[(x, 5)].symbol())
            .collect();
        assert!(
            header.contains("Repositories") && header.contains("Latest Commit"),
            "{header}"
        );
        let mut narrow = Terminal::new(TestBackend::new(50, 45)).unwrap();
        narrow
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        run.key(key(KeyCode::End));
        narrow
            .draw(|frame| run.screen.render(frame, &run.session))
            .unwrap();
        let header: String = (0..50)
            .map(|x| narrow.backend().buffer()[(x, 5)].symbol())
            .collect();
        assert!(header.contains("Latest Commit"), "{header}");
    });
}

fn focus_grid(run: &mut Run<'_, '_>) {
    run.open();
    assert!(matches!(
        dispatch(run, ctrl(KeyCode::Char('j'))),
        Some(Transition::Stay)
    ));
}

#[test]
fn the_same_worktree_has_one_identity_in_every_layout() {
    use crate::dashboard::selection::FocusIdentity;
    let beta_web = FocusIdentity::Worktree {
        environment: "beta".into(),
        repository: "web".into(),
    };
    for (layout, downs, rights) in [
        ("repos-as-rows", 1, 2),
        ("repos-as-columns", 1, 2),
        ("list", 4, 0),
    ] {
        let rig = Rig::new(layout);
        run(&rig, |run| {
            focus_grid(run);
            for _ in 0..downs {
                run.key(key(KeyCode::Down));
            }
            for _ in 0..rights {
                run.key(key(KeyCode::Right));
            }
            assert_eq!(run.screen.focus_identity(), beta_web, "{layout}");
        });
    }
}

#[test]
fn labels_and_the_table_name_what_they_are() {
    use crate::dashboard::detail::TableTarget;
    use crate::dashboard::selection::FocusIdentity;
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        assert_eq!(run.screen.focus_identity(), FocusIdentity::None, "loading");
        run.open();
        assert_eq!(
            run.screen.focus_identity(),
            FocusIdentity::Table {
                name: "ws".into(),
                kind: TableTarget::Root
            }
        );
        dispatch(run, ctrl(KeyCode::Char('j')));
        run.key(key(KeyCode::Down));
        assert_eq!(
            run.screen.focus_identity(),
            FocusIdentity::Workspace,
            "a repository-only label"
        );
    });
    let rig = Rig::new("repos-as-columns");
    run(&rig, |run| {
        focus_grid(run);
        run.key(key(KeyCode::Down));
        assert_eq!(
            run.screen.focus_identity(),
            FocusIdentity::Environment {
                environment: "beta".into()
            },
            "an environment label"
        );
    });
}

#[test]
fn enter_on_each_focus_opens_what_its_identity_names() {
    let rig = Rig::new("repos-as-columns");
    run(&rig, |run| {
        focus_grid(run);
        run.key(key(KeyCode::Down));
        assert!(matches!(
            run.key(key(KeyCode::Enter)),
            Some(Transition::Push(_))
        ));
    });
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        focus_grid(run);
        assert!(matches!(
            run.key(key(KeyCode::Enter)),
            Some(Transition::Stay)
        ));
    });
}
