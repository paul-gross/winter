//! Worktree detail's observations: its own lifecycle through `Screen` and the real scheduler.

use std::sync::mpsc;

use super::*;
use crate::dashboard::observation_fixtures::{FIRST, SECOND, declare, locked};
use crate::dashboard::observers::State;

const BOTH: &str = "\"worktree\", \"environment\"";

/// A healthy workspace whose two plugins observe `scopes`.
fn observed_rig(scopes: &str) -> Rig {
    Rig::over(declare(workspace_files(), scopes), Script::healthy())
}

/// Turns until nothing runs or waits, delivering every result as the loop does.
fn settle_all(run: &mut Run<'_, '_, '_>) {
    for _ in 0..WAIT_TURNS {
        run.work.join();
        match run.done.recv_timeout(WAIT_TURN) {
            Ok(done) => {
                deliver(
                    &mut run.screen,
                    done,
                    &run.stack,
                    &mut run.session,
                    &mut run.work,
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) if run.work.idle() => return,
            Err(_) => {}
        }
    }
    panic!("the work never settled");
}

/// Turns until the observer has been asked `count` times.
fn until_asked(run: &mut Run<'_, '_, '_>, rig: &Rig, count: usize) {
    for _ in 0..WAIT_TURNS {
        if rig.programs.observer.calls_of(FIRST).len() >= count {
            return;
        }
        run.work.join();
        if let Ok(done) = run.done.recv_timeout(WAIT_TURN) {
            deliver(
                &mut run.screen,
                done,
                &run.stack,
                &mut run.session,
                &mut run.work,
            );
        }
    }
    panic!("the observer was not asked");
}

/// What [`FIRST`] holds for the environment header, then each worktree.
fn marks(screen: &WorktreeDetail) -> Vec<String> {
    std::iter::once(None)
        .chain(["api", "web", "docs"].map(Some))
        .map(|repository| {
            let (_, state) = screen
                .observers
                .marks(ENV, repository)
                .find(|(owner, _)| *owner == FIRST)
                .expect("an entry");
            match state {
                State::Spans {
                    spans,
                    target: Some(_),
                } => spans[0].text.clone(),
                State::Waiting { prior: Some(prior) } => format!("waiting {}", prior[0].text),
                other => format!("{other:?}"),
            }
        })
        .collect()
}

fn show(run: &mut Run<'_, '_, '_>) {
    run.screen.shown(Duration::ZERO, &mut run.work);
}

fn hide(run: &mut Run<'_, '_, '_>) {
    run.screen.hidden(Duration::ZERO, &mut run.work);
}

/// Each exchange of [`FIRST`] asks of the environment and all its present worktrees at once.
fn batch() -> Vec<String> {
    ["", "api", "web", "docs"].map(str::to_owned).to_vec()
}

#[test]
fn an_accepted_refresh_observes_the_environment_once_and_the_cursor_and_panes_ask_nothing() {
    let rig = observed_rig(BOTH);
    run(&rig, "api", |run| {
        run.tick(0);
        settle_all(run);
        assert_eq!(rig.programs.observer.calls_of(FIRST), [batch()]);
        assert_eq!(rig.programs.observer.calls_of(SECOND), [batch()]);
        assert_eq!(marks(&run.screen), ["#1"; 4]);

        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Up, KeyCode::Tab] {
            run.key(code);
        }
        run.action("worktree.cursor_right");
        run.drawn(100, 30);
        show(run);
        settle_all(run);
        assert_eq!(rig.programs.observer.calls_of(FIRST), [batch()]);

        run.tick(30);
        settle_all(run);
        assert_eq!(rig.programs.observer.calls_of(FIRST), [batch(), batch()]);
        assert_eq!(marks(&run.screen), ["#2"; 4]);
    });
}

#[test]
fn hiding_during_a_pending_read_cancels_it_and_returning_observes_again() {
    let rig = observed_rig(BOTH);
    run(&rig, "api", |run| {
        run.tick(0);
        settle_all(run);
        let (release, held) = mpsc::channel();
        *locked(&rig.programs.observer.hold) = Some(held);
        run.tick(30);
        until_asked(run, &rig, 2);

        hide(run);
        release.send(()).expect("the exchange is held");
        settle_all(run);
        assert_eq!(marks(&run.screen), ["waiting #1"; 4]);
        assert_eq!(rig.programs.observer.cancelled.load(Ordering::SeqCst), 1);

        // A hidden screen still polls, and observes nothing of what it accepts.
        run.tick(60);
        settle_all(run);
        assert_eq!(rig.programs.observer.calls_of(FIRST).len(), 2);

        show(run);
        show(run);
        settle_all(run);
        assert_eq!(rig.programs.observer.calls_of(FIRST).len(), 3);
        assert_eq!(marks(&run.screen), ["#3"; 4]);
    });
}

#[test]
fn returning_while_a_refresh_runs_observes_only_when_it_is_accepted() {
    let rig = observed_rig(BOTH);
    run(&rig, "api", |run| {
        run.tick(0);
        settle_all(run);
        hide(run);
        run.action("worktree.refresh");

        show(run);
        assert_eq!(marks(&run.screen), ["waiting #1"; 4]);
        assert!(!run.work.running(run.screen.id, WorkKind::Read));
        settle_all(run);

        assert_eq!(rig.programs.observer.calls_of(FIRST).len(), 2);
        assert_eq!(marks(&run.screen), ["#2"; 4]);
    });
}

#[test]
fn a_popped_instances_late_reply_decorates_nothing_in_the_next_one() {
    let rig = observed_rig(BOTH);
    let (release, held) = mpsc::channel();
    *locked(&rig.programs.observer.hold) = Some(held);
    run(&rig, "api", |run| {
        run.tick(0);
        until_asked(run, &rig, 1);

        // What a pop does, and then the same row opened again.
        hide(run);
        run.screen = WorktreeDetail::new(
            501,
            ENV,
            "api",
            Arc::new(rig.launch()),
            &run.session.plugins,
        );
        run.stack = vec![Box::new(OnStack(501))];
        *locked(&rig.programs.observer.fail) = Some("api");
        run.tick(0);
        until_asked(run, &rig, 2);
        for _ in 0..WAIT_TURNS {
            if marks(&run.screen)[1] == "Failed" {
                break;
            }
            let _ = run.next();
        }
        release.send(()).expect("the exchange is held");
        settle_all(run);

        assert_eq!(marks(&run.screen), ["Failed"; 4]);
        assert_eq!(rig.programs.observer.cancelled.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn a_late_reply_after_a_refresh_restores_no_target() {
    let rig = observed_rig(BOTH);
    run(&rig, "api", |run| {
        run.tick(0);
        settle_all(run);
        let (release, held) = mpsc::channel();
        *locked(&rig.programs.observer.hold) = Some(held);
        run.tick(30);
        until_asked(run, &rig, 2);
        *locked(&rig.programs.observer.fail) = Some("api");

        run.action("worktree.refresh");
        until_asked(run, &rig, 2);
        release.send(()).expect("the exchange is held");
        settle_all(run);

        assert_eq!(rig.programs.observer.calls_of(FIRST).len(), 3);
        assert_eq!(marks(&run.screen), ["Failed"; 4]);
    });
}
