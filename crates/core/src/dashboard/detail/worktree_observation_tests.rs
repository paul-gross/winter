//! Worktree detail's observations: its own lifecycle through `Screen` and the real scheduler.

use std::sync::mpsc;

use serde_json::{Value, json};

use super::*;
use crate::dashboard::observation_fixtures::{FIRST, SECOND, declare, locked};
use crate::dashboard::observers::State;

const BOTH: &str = "\"worktree\", \"environment\"";

/// A healthy workspace whose two plugins observe `scopes`.
fn observed_rig(scopes: &str) -> Rig {
    Rig::over(declare(workspace_files(), scopes), Script::healthy())
}

/// Holds every git call while closed, so that a refresh stays running.
struct Gate {
    closed: Arc<AtomicBool>,
    latch: Arc<Latch>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            closed: Arc::default(),
            latch: Latch::closed(),
        }
    }
}

impl Gate {
    fn rig(&self) -> Rig {
        let (closed, latch) = (Arc::clone(&self.closed), Arc::clone(&self.latch));
        let script = Script::with(move |_, _| {
            if closed.load(Ordering::SeqCst) {
                latch.wait();
            }
            None
        });
        Rig::over(declare(workspace_files(), BOTH), script)
    }

    /// Closes the gate until the answer is dropped. A failed assertion drops it too, so the held workers can be
    /// joined.
    #[must_use]
    fn close(&self) -> Closed<'_> {
        self.closed.store(true, Ordering::SeqCst);
        Closed(&self.latch)
    }
}

struct Closed<'a>(&'a Latch);

impl Drop for Closed<'_> {
    fn drop(&mut self) {
        self.0.open();
    }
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
                State::Failed(_) => "Failed".to_owned(),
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
    let gate = Gate::default();
    let rig = gate.rig();
    run(&rig, "api", |run| {
        run.tick(0);
        settle_all(run);
        hide(run);
        let closed = gate.close();
        run.action("worktree.refresh");

        show(run);
        // A read started by the return would answer while the refresh is held.
        assert!(run.done.recv_timeout(Duration::from_millis(200)).is_err());
        assert_eq!(rig.programs.observer.calls_of(FIRST).len(), 1);
        drop(closed);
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
fn a_refresh_cancels_the_pending_read_before_it_is_accepted() {
    let gate = Gate::default();
    let rig = gate.rig();
    run(&rig, "api", |run| {
        run.tick(0);
        settle_all(run);
        let (release, held) = mpsc::channel();
        *locked(&rig.programs.observer.hold) = Some(held);
        run.tick(30);
        until_asked(run, &rig, 2);

        let closed = gate.close();
        run.action("worktree.refresh");
        release.send(()).expect("the exchange is held");
        for _ in 0..WAIT_TURNS {
            if rig.programs.observer.cancelled.load(Ordering::SeqCst) == 1
                || marks(&run.screen)[0] == "#2"
            {
                break;
            }
            let _ = run.next();
        }

        // The late reply restores neither spans nor a target.
        assert_eq!(marks(&run.screen), ["waiting #1"; 4]);
        assert_eq!(rig.programs.observer.cancelled.load(Ordering::SeqCst), 1);
        drop(closed);
        settle_all(run);
        assert_eq!(marks(&run.screen), ["#3"; 4]);
    });
}

/// A failed api whose reason holds an escape sequence, an empty web, and a long docs.
fn states(subject: &str) -> Value {
    match subject {
        "aa" => json!({"error": "down \u{1b}[31m"}),
        "aw" => json!({"empty": true}),
        _ => json!({"spans": [{"text": "word ".repeat(400), "tone": "normal"}]}),
    }
}

fn row(lines: &[String], needle: &str) -> usize {
    lines
        .iter()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("missing {needle:?}\n{}", lines.join("\n")))
}

fn long(_: &str) -> Value {
    json!({"spans": [{"text": "m".repeat(200), "tone": "normal"}]})
}

/// The row of the section's heading, which the table's column of the same name is not.
fn section(lines: &[String]) -> Option<usize> {
    lines.iter().position(|line| line.trim() == "Contributions")
}

#[test]
fn a_failure_shows_its_reason_escaped_and_the_other_states_keep_their_marks() {
    let branch = "b".repeat(60);
    let script = Script::with(move |cwd, args| {
        if args.first().is_none_or(|arg| arg != "status") {
            return None;
        }
        Some(if cwd == Path::new("/ws/alpha/docs") {
            exited(128, "broken")
        } else {
            finished(&format!(
                "# branch.oid abc\0# branch.head {branch}\0# branch.upstream origin/topic\0\
                 # branch.ab +0 -0\0"
            ))
        })
    });
    let rig = Rig::over(declare(workspace_files(), "\"worktree\""), script);
    *locked(&rig.programs.observer.scripts) = vec![(FIRST, states), (SECOND, states)];
    run(&rig, "api", |run| {
        hide(run);
        run.tick(0);
        settle_all(run);
        let (lines, _) = run.drawn(100, 30);
        // A long branch narrows rather than push the observations off screen.
        let header = &lines[row(&lines, "Status")];
        assert!(header.contains("Contributions"), "{header}");
        assert!(lines[row(&lines, " api ")].contains("alpha-p:~ zeta-p:~"));
        assert!(lines[row(&lines, " docs ")].contains("alpha-p:? zeta-p:?"));

        show(run);
        settle_all(run);
        let (lines, _) = run.drawn(100, 30);
        assert!(lines[row(&lines, " api ")].contains("alpha-p:! zeta-p:!"));
        assert!(!lines[row(&lines, " web ")].contains("alpha-p:"));
        let at = row(&lines, "alpha-p:! down ^[[31m");
        assert!(at > section(&lines).expect("the section"));
        assert!(at < row(&lines, "Commit History"));
    });
}

#[test]
fn text_that_does_not_fit_takes_rows_from_history_alone_and_ends_clipped() {
    let rig = observed_rig("\"worktree\"");
    *locked(&rig.programs.observer.scripts) = vec![(FIRST, states), (SECOND, states)];
    run(&rig, "web", |run| {
        run.tick(0);
        settle_all(run);
        let (empty, _) = run.drawn(100, 24);
        assert_eq!(section(&empty), None, "{empty:#?}");
        run.key(KeyCode::Down);
        settle_all(run);
        let (full, _) = run.drawn(100, 24);

        for heading in ["Overview", "Working Tree"] {
            assert_eq!(row(&empty, heading), row(&full, heading));
        }
        let history = row(&full, "Commit History");
        assert!(full[history - 1].trim_end().ends_with('…'), "{full:#?}");
        assert!(
            full[history + 1..]
                .iter()
                .any(|line| line.contains("* abc"))
        );
    });
}

#[test]
fn a_long_environment_mark_is_clipped_to_half_of_the_header() {
    let rig = observed_rig("\"environment\"");
    *locked(&rig.programs.observer.scripts) = vec![(FIRST, long), (SECOND, long)];
    run(&rig, "api", |run| {
        run.tick(0);
        settle_all(run);

        let (lines, _) = run.drawn(80, 30);

        let header = &lines[row(&lines, "Repositories  Alpha")];
        assert!(header.contains("topic"), "{header}");
        let (_, marks) = header.split_once("alpha-p:").expect("the mark");
        assert!(marks.trim_end().ends_with('…'), "{header}");
        assert!(
            marks.trim_end().chars().count() <= 40 - "alpha-p:".len(),
            "{header}"
        );
    });
}
