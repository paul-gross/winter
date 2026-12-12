// Cell-level drawing coverage, as a child of workspace_tests.

use super::*;

impl Rig {
    fn many_environments() -> Self {
        let mut files = MemoryFiles::default().with(CONFIG, PROJECTS.as_bytes());
        let mut state = String::from("[env_index]\n");
        for i in 1..=14 {
            let name = format!("environment{i:02}");
            state.push_str(&format!("{name} = {i}\n"));
            files = files.with(&format!("/ws/{name}/api/.git"), b"gitdir: /elsewhere\n");
        }
        files = files.with(STATE, state.as_bytes());
        Self {
            files: SessionFiles::over(files),
            programs: Git::default(),
            host: MemoryHost::default(),
            env: ProcessEnv::from_vars([]),
            stop: AtomicBool::new(false),
        }
    }
}

fn lines(buffer: &Buffer) -> Vec<String> {
    (0..45)
        .map(|y| (0..160).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

fn locate(buffer: &Buffer, needle: &str) -> (u16, u16) {
    for y in 0..45 {
        for x in 0..160 {
            let suffix: String = (x..160).map(|at| buffer[(at, y)].symbol()).collect();
            if suffix.starts_with(needle) {
                return (x, y);
            }
        }
    }
    panic!("missing {needle:?}\n{}", lines(buffer).join("\n"));
}

struct FollowingGit;
impl RunPrograms for FollowingGit {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        if call.args.first().is_some_and(|arg| *arg == "status") {
            let upstream = match call.cwd.to_str() {
                Some("/ws/alpha/api") => Some("ignored"),
                Some("/ws/alpha/web") => Some("alpha-branch"),
                Some("/ws/alpha/docs") => Some("alpha-other"),
                Some("/ws/beta/api") => Some("ignored"),
                Some("/ws/beta/web" | "/ws/beta/docs") => Some("beta-branch"),
                _ => None,
            };
            if let Some(upstream) = upstream {
                return Ok(Finished {
                    exit: Exit::Code(0),
                    stdout: format!("# branch.oid abc\0# branch.head topic\0# branch.upstream origin/{upstream}\0# branch.ab +0 -0\0").into_bytes(),
                    stderr: vec![],
                });
            }
        }
        Git::default().run(call)
    }
}

#[test]
fn environment_labels_show_following_branches_in_both_grid_layouts() {
    for layout in ["repos-as-rows", "repos-as-columns"] {
        let rig = Rig::new(layout);
        let programs = FollowingGit;
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let session = rig.session();
            let screen = WorkspaceScreen::new(&session);
            let stack: Vec<Box<dyn Screen>> = vec![Box::new(Held(screen.id()))];
            let (sender, done) = mpsc::channel();
            let mut ports = rig.shared();
            ports.programs = &programs;
            let work = Work::new(scope, &writer, &crate::dashboard::work::NO_HOMES, sender, &rig.stop, ports);
            let mut run = Run {
                screen,
                session,
                work,
                done,
                stack,
            };
            run.open();
            let b = run.buffer();
            for (label, expected) in [("Alpha", "alpha-branch+1"), ("Beta", "beta-branch")] {
                let (x, y) = locate(&b, label);
                let actual: String = (x..x + expected.len() as u16)
                    .map(|column| b[(column, y + 1)].symbol())
                    .collect();
                assert_eq!(actual, expected, "{layout}\n{}", lines(&b).join("\n"));
            }
        });
    }
}

#[test]
fn layouts_place_each_environment_project_and_remote_in_its_table() {
    for layout in ["repos-as-rows", "repos-as-columns", "list", "auto"] {
        let rig = Rig::new(layout);
        run(&rig, |run| {
            run.open();
            let b = run.buffer();
            let all = lines(&b).join("\n");
            let (_, label_y) = locate(&b, "Feature Repositories");
            let alpha = locate(&b, "Alpha");
            let beta = locate(&b, "Beta");
            let pin = locate(&b, "📌");
            let api = locate(&b, "api");
            let web = locate(&b, "web");
            let docs = locate(&b, "docs");
            assert!(alpha.1 > label_y && beta.1 > label_y, "{layout}\n{all}");
            assert!(pin.1 == api.1 && pin.0 < api.0, "{layout}\n{all}");
            if layout == "repos-as-rows" || layout == "auto" {
                if layout == "auto" {
                    assert!(all.contains("auto→repos-as-rows"), "{all}");
                }
                assert_eq!(alpha.1, beta.1);
                assert!(alpha.0 < beta.0);
                assert!(api.1 < web.1 && web.1 < docs.1);
                assert!(
                    all.contains("origin/topic") || all.contains("main"),
                    "{all}"
                );
            } else if layout == "list" {
                assert!(alpha.1 < beta.1);
                assert!(api.1 < web.1 && web.1 < docs.1);
                assert!(all.matches("origin/topic").count() >= 6, "{all}");
                for heading in ["Env", "Project", "Remote", "Git status", "Services"] {
                    assert!(all.contains(heading), "{heading}\n{all}");
                }
            } else {
                assert_eq!(api.1, web.1);
                assert_eq!(web.1, docs.1);
                assert!(api.0 < web.0 && web.0 < docs.0);
                assert!(alpha.1 < beta.1);
            }
        });
    }
}

#[test]
fn table_and_legend_are_drawn_with_their_cell_styles() {
    let rig = Rig::new("repos-as-rows");
    rig.programs.broken.store(true, Ordering::SeqCst);
    run(&rig, |run| {
        run.open();
        let b = run.buffer();
        let all = lines(&b).join("\n");
        for text in [
            "Repositories",
            "Branch",
            "Status",
            "Latest Commit",
            "ahead of main",
            "behind main",
            "uncommitted",
            "ahead/behind tracking",
            "upstream not pushed yet",
            "cannot be read",
            "Services",
            "30s",
        ] {
            assert!(all.contains(text), "missing {text}\n{all}");
        }
        assert!(!all.contains("tmux running"), "inactive provider\n{all}");
        let commit = locate(&b, "a subject");
        assert!(b[commit].modifier.contains(Modifier::DIM));
        let clean = locate(&b, "·");
        assert!(b[clean].modifier.contains(Modifier::DIM));
        let (x, y) = locate(&b, "web ?");
        assert_eq!(b[(x + 4, y)].fg, Color::Magenta);
        let (x, y) = locate(&b, "+N");
        assert_eq!(b[(x, y)].fg, Color::Green);
        assert!(b[(x + 3, y)].modifier.contains(Modifier::DIM));
    });
}

#[test]
fn services_wrap_to_additional_rows() {
    let rig = Rig::many_environments();
    run(&rig, |run| {
        run.open();
        let b = run.buffer();
        let (x, y) = locate(&b, "Services");
        let (_, last_y) = locate(&b, "environment14");
        assert!(
            last_y > y,
            "services should wrap from column {x}:\n{}",
            lines(&b).join("\n")
        );
    });
}

#[test]
fn narrow_legend_keeps_every_entry_while_refreshing() {
    let rig = Rig::new("repos-as-rows");
    run(&rig, |run| {
        run.open();
        rig.files.hold(CONFIG);
        struct Release<'a>(&'a SessionFiles);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.release(CONFIG);
            }
        }
        let _release = Release(&rig.files);
        run.screen.on_action(
            ActionId("workspace.refresh"),
            &mut run.session,
            &mut run.work,
        );
        let mut terminal = Terminal::new(TestBackend::new(60, 45)).expect("terminal");
        terminal
            .draw(|f| run.screen.render(f, &run.session))
            .expect("draw");
        let b = terminal.backend().buffer();
        let text = (0..45)
            .map(|y| (0..60).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for entry in [
            "ahead of main",
            "behind main",
            "uncommitted",
            "ahead/behind tracking",
            "upstream not pushed yet",
            "clean",
            "not held",
            "cannot be read",
            "refreshing…",
        ] {
            assert!(normalized.contains(entry), "missing {entry}:\n{text}");
        }
    });
}

#[test]
fn active_tmux_badges_and_legend_are_visible_in_each_layout() {
    for layout in ["repos-as-rows", "repos-as-columns", "list"] {
        let rig = Rig::new(layout);
        // A declaration parse failure leaves the provider active but its state unknown.
        rig.files
            .put("/ws/.winter/config/service-tmux/config.toml", b"invalid [");
        run(&rig, |run| {
            run.open();
            let b = run.buffer();
            let all = lines(&b).join("\n");
            for entry in [
                "tmux running",
                "tmux stopped",
                "tmux unknown",
                "? alpha",
                "? beta",
            ] {
                assert!(all.contains(entry), "{layout}: {entry}\n{all}");
            }
            if layout == "list" {
                let (_, y) = locate(&b, "Alpha");
                assert!((80..120).any(|x| b[(x, y)].symbol() == "?"), "{all}");
            } else {
                assert!(all.contains("Alpha ?") && all.contains("Beta ?"), "{all}");
            }
        });
    }
}

#[test]
fn empty_environment_grid_has_no_headings_or_rows_in_every_layout() {
    for layout in ["repos-as-rows", "repos-as-columns", "list", "auto"] {
        let rig = Rig::new(layout);
        rig.files.put(STATE, b"[env_index]\n");
        rig.files.put(
            CONFIG,
            format!("env_aliases = []\n{PROJECTS}\n[tui.dashboard]\nlayout = \"{layout}\"\n")
                .as_bytes(),
        );
        run(&rig, |run| {
            run.open();
            let b = run.buffer();
            let all = lines(&b).join("\n");
            let (_, label) = locate(&b, "Feature Repositories");
            let (_, services) = locate(&b, "Services");
            let (_, legend) = locate(&b, "+N");
            for y in label + 1..legend {
                assert!(
                    lines(&b)[usize::from(y)].trim().is_empty(),
                    "{layout}\n{all}"
                );
            }
            assert!(services > legend);
            assert!(all.contains("No worktrees"), "{layout}\n{all}");
        });
    }
}

#[test]
fn standalone_table_has_header_and_at_most_eleven_visible_data_rows() {
    let rig = Rig::new("repos-as-rows");
    let mut config = PROJECTS.to_string();
    for i in 0..15 {
        config.push_str(&format!("[[standalone_repository]]\nname = \"s{i:02}\"\n"));
    }
    rig.files.put(CONFIG, config.as_bytes());
    run(&rig, |run| {
        run.open();
        let b = run.buffer();
        let (_, header) = locate(&b, "Latest Commit");
        let (_, first) = locate(&b, "s00");
        let (_, last) = locate(&b, "s09");
        assert_eq!(first, header + 2); // root occupies the first data row
        assert_eq!(last, header + 11);
        assert!(!lines(&b).join("\n").contains("s10"));
        let (_, feature) = locate(&b, "Feature Repositories");
        assert!(feature > last);
    });
}

struct EscapedGit;
impl RunPrograms for EscapedGit {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let first = call.args.first().map(|s| s.to_string_lossy());
        if call.cwd == Path::new("/ws") && first.as_deref() == Some("symbolic-ref") {
            return Ok(Finished {
                exit: Exit::Code(1),
                stdout: vec![],
                stderr: vec![],
            });
        }
        if call.cwd == Path::new("/ws") && first.as_deref() == Some("status") {
            return Ok(Finished {
                exit: Exit::Code(0),
                stdout: b"# branch.oid abc\0# branch.head (detached)\0".to_vec(),
                stderr: vec![],
            });
        }
        if call.cwd == Path::new("/ws") && first.as_deref() == Some("log") {
            return Ok(Finished {
                exit: Exit::Code(0),
                stdout: b"evil\x1b[31m\tend\n".to_vec(),
                stderr: vec![],
            });
        }
        Git::default().run(call)
    }
}

#[test]
fn detached_branch_fallback_and_repository_text_are_safe_in_cells() {
    let rig = Rig::new("repos-as-rows");
    let git = EscapedGit;
    let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
        let session = rig.session();
        let screen = WorkspaceScreen::new(&session);
        let stack: Vec<Box<dyn Screen>> = vec![Box::new(Held(screen.id()))];
        let (sender, done) = mpsc::channel();
        let mut ports = rig.shared();
        ports.programs = &git;
        let work = Work::new(scope, &writer, &crate::dashboard::work::NO_HOMES, sender, &rig.stop, ports);
        let mut run = Run {
            screen,
            session,
            work,
            done,
            stack,
        };
        run.open();
        let b = run.buffer();
        let (x, y) = locate(&b, "ws");
        assert_eq!(b[(x + 41, y)].symbol(), "—", "{}", lines(&b).join("\n"));
        assert!(lines(&b).join("\n").contains("evil^[[31m end"));
        for y in 0..45 {
            for x in 0..160 {
                assert!(!b[(x, y)].symbol().chars().any(char::is_control));
            }
        }
    });
}

struct TmuxAndSource;
impl RunPrograms for TmuxAndSource {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let args: Vec<_> = call.args.iter().map(|a| a.to_string_lossy()).collect();
        if args.iter().any(|a| a == "has-session") {
            let stopped = args.iter().any(|a| a.contains("-beta:"));
            return Ok(Finished {
                exit: Exit::Code(i32::from(stopped)),
                stdout: vec![],
                stderr: if stopped {
                    b"can't find session".to_vec()
                } else {
                    vec![]
                },
            });
        }
        if call.cwd == Path::new("/ws/projects/web") && args.first().is_some_and(|a| a == "status")
        {
            return Ok(Finished {
                exit: Exit::Code(0),
                stdout: b"# branch.oid abc\0# branch.head topic\0# branch.upstream origin/topic\0# branch.ab +0 -0\0? dirty.txt\0".to_vec(),
                stderr: vec![],
            });
        }
        Git::default().run(call)
    }
}

#[test]
fn running_and_stopped_badges_and_dirty_source_marks_follow_layouts() {
    for layout in ["repos-as-rows", "repos-as-columns", "list"] {
        let mut rig = Rig::new(layout);
        rig.files.put(
            CONFIG,
            format!(
                "service_prefix = \"fixture\"\n{PROJECTS}\n[tui.dashboard]\nlayout = \"{layout}\"\n"
            )
            .as_bytes(),
        );
        rig.files
            .put("/ws/.winter/config/service-tmux/config.toml", b"");
        rig.host
            .state
            .lock()
            .unwrap()
            .executable
            .insert("/fixture-bin/tmux".into());
        rig.env = ProcessEnv::from_vars([("PATH".into(), "/fixture-bin".into())]);
        let programs = TmuxAndSource;
        let writer = crate::files::MemoryTree::default();
        thread::scope(|scope| {
            let session = rig.session();
            let screen = WorkspaceScreen::new(&session);
            let stack: Vec<Box<dyn Screen>> = vec![Box::new(Held(screen.id()))];
            let (sender, done) = mpsc::channel();
            let mut ports = rig.shared();
            ports.programs = &programs;
            let work = Work::new(scope, &writer, &crate::dashboard::work::NO_HOMES, sender, &rig.stop, ports);
            let mut run = Run {
                screen,
                session,
                work,
                done,
                stack,
            };
            run.open();
            let b = run.buffer();
            let text = lines(&b).join("\n");
            assert!(
                text.contains("● alpha") && text.contains("○ beta"),
                "{layout}\n{text}"
            );
            if layout == "list" {
                let (_, a) = locate(&b, "Alpha");
                let (_, z) = locate(&b, "Beta");
                assert!((80..120).any(|x| b[(x, a)].symbol() == "●"), "{text}");
                assert!((80..120).any(|x| b[(x, z)].symbol() == "○"), "{text}");
                assert_eq!(text.matches("web 1 file").count(), 2, "{text}");
            } else {
                assert!(
                    text.contains("Alpha ●") && text.contains("Beta ○"),
                    "{text}"
                );
                assert!(text.contains("web 1 file"), "{text}");
            }
            let (x, y) = locate(&b, "web 1 file");
            assert_eq!(b[(x + 4, y)].fg, Color::Red);
        });
    }
}
