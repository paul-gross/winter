//! Snapshot transitions driven through pushed detail screens and their workers.

use super::*;
use crate::dashboard::collect::TmuxState;
use crate::dashboard::terminal::KeyCode;
use crate::dashboard::work::Outcome;

fn key(code: KeyCode) -> Key {
    Key {
        code,
        modifiers: Default::default(),
    }
}

impl Run<'_, '_> {
    fn press(&mut self, code: KeyCode) -> Option<Transition> {
        self.screen
            .on_key(key(code), &mut self.session, &mut self.work)
    }

    fn open_detail(&mut self, mut detail: Box<dyn Screen>) -> (String, Option<TmuxState>) {
        let mut tmux = None;
        let id = detail.id();
        self.stack.push(Box::new(Held(id)));
        detail.on_tick(Duration::ZERO, &mut self.session, &mut self.work);
        // These fixtures have a readable environment and a selected launch project, so the
        // refresh always starts one detail load. Receive both even if their workers already ended.
        for expected in [WorkKind::Refresh, WorkKind::Detail] {
            let mut received = None;
            for _ in 0..1000 {
                self.work.join();
                if let Ok(done) = self.done.recv_timeout(Duration::from_millis(5)) {
                    received = Some(done);
                    break;
                }
            }
            let done = received.expect("detail worker completed within the test bound");
            assert!(self.work.accepts(&done.ticket, &self.stack));
            assert_eq!(done.ticket.kind, expected);
            if let Outcome::Environment(_, state, _) = &done.outcome {
                tmux = *state;
            }
            detail.on_done(done, &mut self.session, &mut self.work);
        }
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| detail.render(f, &self.session)).unwrap();
        let b = terminal.backend().buffer();
        let text = (0..40)
            .map(|y| (0..120).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        self.stack.pop();
        (text, tmux)
    }
}

#[test]
fn grid_label_and_selected_cells_open_actual_detail_using_launch_config() {
    for layout in ["repos-as-rows", "repos-as-columns"] {
        let rig = Rig::new();
        let launch = format!(
            "main_branch = \"main\"\n[[project_repository]]\nname = \"api\"\n[[project_repository]]\nname = \"web\"\n[tui.dashboard]\nlayout = \"{layout}\"\n"
        );
        rig.files.put("/ws/.winter/config.toml", launch.as_bytes());
        run(&rig, |r| {
            r.tick(0);
            assert!(r.next());
            let changed = format!(
                "main_branch = \"main\"\n[[project_repository]]\nname = \"web\"\n[tui.dashboard]\nlayout = \"{layout}\"\n"
            );
            rig.files.put("/ws/.winter/config.toml", changed.as_bytes());
            r.refresh();
            assert!(r.next());
            r.press(KeyCode::Tab);
            if layout == "repos-as-rows" {
                assert!(matches!(r.press(KeyCode::Enter), Some(Transition::Stay)));
                r.press(KeyCode::Right);
            }
            let Some(Transition::Push(detail)) = r.press(KeyCode::Enter) else {
                panic!("expected worktree detail")
            };
            assert_eq!(detail.kind(), ScreenKind::Worktree);
            let (text, tmux) = r.open_detail(detail);
            assert!(text.contains("Alpha"), "{layout}: {text}");
            assert!(tmux.is_none());
            assert!(
                text.contains("api") && text.contains("web"),
                "launch projects missing: {text}"
            );
            let selected = if layout == "repos-as-rows" {
                "web"
            } else {
                "api"
            };
            assert!(text.lines().any(|line| line.trim() == selected), "{text}");
            if layout == "repos-as-columns" {
                r.press(KeyCode::Right);
                let Some(Transition::Push(detail)) = r.press(KeyCode::Enter) else {
                    panic!("expected selected worktree detail")
                };
                let (text, _) = r.open_detail(detail);
                assert!(text.lines().any(|line| line.trim() == "web"), "{text}");
            }
        });
    }
}

#[test]
fn detail_retains_first_accepted_inactive_tmux_setup_after_activation() {
    let rig = Rig::new();
    run(&rig, |r| {
        r.tick(0);
        assert!(r.next());
        // A malformed declaration makes activation observable if detail wrongly reloads it.
        rig.files
            .put("/ws/.winter/config/service-tmux/config.toml", b"invalid [");
        r.refresh();
        assert!(r.next());
        let before = r.locations().len();
        r.press(KeyCode::Tab);
        r.press(KeyCode::Right);
        let Some(Transition::Push(detail)) = r.press(KeyCode::Enter) else {
            panic!("expected detail")
        };
        let (text, tmux) = r.open_detail(detail);
        assert!(text.contains("Alpha"), "{text}");
        assert!(tmux.is_none());
        assert_eq!(
            r.locations().len(),
            before,
            "detail must keep inactive tmux setup"
        );
    });
}

#[test]
fn detail_retains_first_accepted_failed_tmux_setup_after_repair() {
    let rig = Rig::new();
    rig.files
        .put("/ws/.winter/config/service-tmux/config.toml", b"invalid [");
    run(&rig, |r| {
        r.tick(0);
        assert!(r.next());
        rig.files
            .put("/ws/.winter/config/service-tmux/config.toml", b"");
        r.refresh();
        assert!(r.next());
        let before = r.locations().len();
        r.press(KeyCode::Tab);
        r.press(KeyCode::Right);
        let Some(Transition::Push(detail)) = r.press(KeyCode::Enter) else {
            panic!("expected detail")
        };
        let (text, tmux) = r.open_detail(detail);
        assert!(text.contains("Alpha"), "{text}");
        assert!(matches!(tmux, Some(TmuxState::Unknown)));
        assert_eq!(r.locations().len(), before);
    });
}
