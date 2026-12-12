//! End-to-end matrix refreshes over the session's in-memory ports.

use super::*;
use crate::Vendor;
use crate::agent_models::matrix;
use crate::diagnostics::Diagnostics;
use crate::harness::agents::serialize;
use ratatui_core::style::Modifier;

fn cursor_line(buffer: &Buffer) -> Option<String> {
    (0..buffer.area.height).find_map(|y| {
        (0..buffer.area.width)
            .any(|x| buffer[(x, y)].modifier.contains(Modifier::REVERSED))
            .then(|| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
    })
}

#[test]
fn refresh_keeps_and_clamps_the_focused_global_row() {
    let rig = Rig::over(
        MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"")
            .with(
                "/ws/.winter/config.local.toml",
                b"[model_tiers.zeta]\nclaude = 'zeta-model'\n",
            ),
    );
    let files = &rig.files;
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Hold(Box::new(|| rig.roots.ended() >= 1)),
        press('M'),
        Step::Wait("zeta"),
        Step::Key(Key {
            code: KeyCode::Tab,
            modifiers: Modifiers::default(),
        }),
        Step::Key(Key {
            code: KeyCode::End,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        }),
        Step::Snap,
        Step::Do(Box::new(move || {
            files.put("/ws/.winter/config.local.toml", b"")
        })),
        press('r'),
        Step::Hold(Box::new(|| matrix_processed(2))),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(
        cursor_line(&ran.seen.snap_buffers[0])
            .unwrap()
            .contains("zeta")
    );
    assert!(
        cursor_line(&ran.seen.snap_buffers[1])
            .unwrap()
            .contains("sonnet")
    );
}

#[test]
fn body_end_reveals_unmatched_override_in_a_tall_view() {
    let mut local = String::new();
    for i in 0..30 {
        local.push_str(&format!("[model_tiers.tier{i:02}]\nclaude = 'model'\n"));
    }
    let rig = Rig::over(
        MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                b"[agent_model_overrides]\nabsent = 'sonnet'\n",
            )
            .with("/ws/.winter/config.local.toml", local.as_bytes()),
    );
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Hold(Box::new(|| rig.roots.ended() >= 1)),
        press('M'),
        Step::Wait("fable"),
        Step::Key(Key {
            code: KeyCode::BackTab,
            modifiers: Modifiers::default(),
        }),
        Step::Key(Key {
            code: KeyCode::End,
            modifiers: Modifiers::default(),
        }),
        Step::Wait("Overrides matching no installed agent: absent"),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(ran.seen.snaps[0].contains("Overrides matching no installed agent: absent"));
}

#[test]
fn refresh_keeps_second_global_row_after_an_edit() {
    let rig = Rig::new();
    let files = &rig.files;
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Hold(Box::new(|| rig.roots.ended() >= 1)),
        press('M'),
        Step::Wait("fable"),
        Step::Key(Key {
            code: KeyCode::Tab,
            modifiers: Modifiers::default(),
        }),
        press('j'),
        Step::Snap,
        Step::Do(Box::new(move || {
            files.put(
                "/ws/.winter/config.local.toml",
                b"[model_tiers.sonnet]\nclaude = 'edited-model'\n",
            )
        })),
        press('r'),
        Step::Hold(Box::new(|| matrix_processed(2))),
        Step::Wait("edited-model"),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    let first = cursor_line(&ran.seen.snap_buffers[0]).unwrap();
    let after = cursor_line(&ran.seen.snap_buffers[1]).unwrap();
    assert!(first.trim_start().starts_with("haiku"), "{first}");
    assert!(after.trim_start().starts_with("haiku"), "{after}");
}

#[test]
fn failed_first_load_then_recovery_focuses_code_defaults() {
    let rig = Rig::new();
    let files = &rig.files;
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Hold(Box::new(|| rig.roots.ended() >= 1)),
        Step::Do(Box::new(move || {
            files.put("/ws/.winter/config.toml", b"[[broken")
        })),
        press('M'),
        Step::Wait("config error:"),
        Step::Snap,
        Step::Do(Box::new(move || {
            files.put("/ws/.winter/config.toml", CONFIG.as_bytes())
        })),
        press('r'),
        Step::Hold(Box::new(|| matrix_processed(2))),
        Step::Wait("fable"),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(cursor_line(&ran.seen.snap_buffers[0]).is_none());
    assert!(
        cursor_line(&ran.seen.snap_buffers[1])
            .unwrap()
            .contains("fable")
    );
}

#[test]
fn extension_and_copy_changes_are_observed_on_refresh_and_reopen() {
    const LOCAL: &str = "/ws/.winter/config.local.toml";
    const COPY: &str = "/ws/.claude/agents/kit-review.md";
    let mut rig = Rig::over(
        MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                b"[[standalone_repository]]\nname = 'rev'\n[agent_model_overrides]\nabsent = 'sonnet'\n",
            )
            .with("/ws/rev/winter-ext.toml", b"prefix = 'kit'\n")
            .with(
                "/ws/rev/agents/review.md",
                b"---\nname: review\ndescription: Reviews a change\nmodel: sonnet\n---\nRead the diff.\n",
            ),
    );
    // Any program call during this session fails the test.
    rig.behaviour = Behaviour::Panics;
    let files = &rig.files;
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        Step::Hold(Box::new(|| rig.roots.ended() >= 1)),
        press('M'),
        Step::Wait("Overrides matching no installed agent: absent"),
        Step::Snap,
        Step::Do(Box::new(move || {
            files.put(LOCAL, b"[model_tiers.sonnet]\nclaude = 'LOCALMODEL'\n");
            let matrix = matrix::build(
                files,
                Path::new("/ws"),
                &mut Diagnostics {
                    err: &mut Vec::new(),
                    log: Log::DEFAULT,
                },
            )
            .unwrap();
            let native = matrix
                .agents
                .iter()
                .find(|entry| entry.agent == "review" && entry.vendor == Vendor::Claude)
                .unwrap()
                .native
                .as_ref()
                .unwrap();
            files.put(COPY, &serialize(native));
        })),
        press('r'),
        Step::Wait("LOCALMODEL"),
        Step::Snap,
        press('q'),
        Step::Wait(WORKSPACE),
        press('M'),
        Step::Wait("LOCALMODEL"),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    let [first, refreshed, reopened] = ran.seen.snaps.as_slice() else {
        panic!("{:?}", ran.seen.snaps);
    };
    assert!(first.contains("review") && first.contains("rev"), "{first}");
    let first_row = first.lines().find(|line| line.contains("review")).unwrap();
    assert!(first_row.contains("[missing]"), "{first}");
    for screen in [refreshed, reopened] {
        assert!(screen.contains("LOCALMODEL"), "{screen}");
        assert!(screen.contains("config.local.toml"), "{screen}");
        let row = screen.lines().find(|line| line.contains("review")).unwrap();
        assert!(!row.contains("[missing]"), "{screen}");
        assert!(!row.contains("[stale]"), "{screen}");
        assert!(
            screen.contains("Overrides matching no installed agent: absent"),
            "{screen}"
        );
    }
    assert!(rig.files.writes().is_empty());
}

const STARTED: &str = "Running winter ws init…";
const COMPLETE: &str = "winter ws init complete";
const BUSY: &str = "winter ws init is still running";
const CONFIG_PATH: &str = "/ws/.winter/config.toml";

fn init_rig() -> Rig {
    let mut rig=Rig::over(MemoryFiles::default()
 .with(CONFIG_PATH,b"[[standalone_repository]]\nname = 'rev'\ncmd = ['setup']\n")
 .with("/ws/rev/winter-ext.toml",b"prefix = 'kit'\n")
 .with("/ws/rev/agents/review.md",b"---\nname: review\ndescription: Reviews a change\nmodel: sonnet\n---\nRead the diff.\n"));
    rig.behaviour = Behaviour::Init;
    rig
}

fn loaded<'a>(count: usize) -> Step<'a> {
    Step::Hold(Box::new(move || matrix_processed(count)))
}

#[test]
fn init_writes_copies_reloads_once_and_keeps_focus_across_a_session_wide_run() {
    let rig = init_rig();
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('M'),
        loaded(1),
        Step::Snap,
        press('i'),
        Step::Wait(STARTED),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        press('i'),
        Step::Snap,
        press('q'),
        press('M'),
        loaded(2),
        press('i'),
        Step::Snap,
        Step::Key(Key {
            code: KeyCode::Tab,
            modifiers: Modifiers::default(),
        }),
        Step::Key(Key {
            code: KeyCode::Down,
            modifiers: Modifiers::default(),
        }),
        Step::Snap,
        Step::Do(Box::new(|| rig.gate.open())),
        loaded(3),
        Step::Snap,
        press('q'),
        press('L'),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    let snaps = &ran.seen.snaps;
    let footer = last_row(&snaps[0])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(footer, "q Back r Refresh i ws init");
    assert!(
        snaps[0]
            .lines()
            .any(|row| row.contains("review") && row.contains("[missing]")),
        "{}",
        snaps[0]
    );
    assert_eq!(snaps[1].matches(BUSY).count(), 1);
    assert_eq!(snaps[2].matches(BUSY).count(), 2);
    assert_eq!(snaps[4].matches(COMPLETE).count(), 1, "{}", snaps[4]);
    assert!(
        snaps[4]
            .lines()
            .any(|row| row.contains("review") && !row.contains("[missing]")),
        "{}",
        snaps[4]
    );
    let focused = cursor_line(&ran.seen.snap_buffers[3]).unwrap();
    assert_eq!(focused, cursor_line(&ran.seen.snap_buffers[4]).unwrap());
    assert!(snaps[5].contains(HISTORY));
    assert!(ran.seen.screens.iter().all(|s| !s.contains("setup-output")));
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
    assert_eq!(locked(&rig.gate.state).0, 1);
    let roots = locked(&rig.roots.opened);
    assert_eq!(
        roots
            .iter()
            .filter(|r| r.name == roots::LOAD_AGENT_MATRIX)
            .count(),
        3
    );
    let runs = roots
        .iter()
        .filter(|r| r.name == "dashboard ws init")
        .collect::<Vec<_>>();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].ended && runs[0].operations.contains(&"git rev-parse"));
    assert!(locked(&rig.roots.outside).is_empty());
}

#[test]
fn init_warns_once_and_finishes_on_the_workspace_after_back() {
    let rig = init_rig();
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('M'),
        loaded(1),
        press('i'),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        press('q'),
        Step::Do(Box::new(|| rig.host.sleep(Duration::from_secs(59)))),
        Step::Pass(TICK),
        Step::Snap,
        Step::Do(Box::new(|| rig.host.sleep(Duration::from_secs(2)))),
        Step::Pass(TICK * 3),
        Step::Snap,
        Step::Do(Box::new(|| rig.host.sleep(Duration::from_secs(9)))),
        Step::Pass(TICK),
        Step::Snap,
        Step::Do(Box::new(|| rig.gate.open())),
        Step::Wait(COMPLETE),
        Step::Snap,
        press('q'),
    ]);
    ran.success();
    let snaps = &ran.seen.snaps;
    assert!(!snaps[0].contains(BUSY));
    assert_eq!(snaps[1].matches("still running after 60s").count(), 1);
    assert!(snaps[1].contains("background"));
    assert!(!snaps[2].contains(BUSY));
    assert!(snaps[3].contains(WORKSPACE));
}

#[test]
fn init_quit_restores_terminal_before_joining_and_discards_the_result() {
    let rig = init_rig();
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('M'),
        loaded(1),
        press('i'),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(ran.position("drop") < ran.position("setup ended"));
    assert!(
        ran.seen
            .screens
            .iter()
            .all(|s| !s.contains(COMPLETE) && !s.contains("ws init failed"))
    );
    assert!(PROCESSED.with_borrow(|tickets| tickets.iter().all(|t| t.kind != WorkKind::Init)));
    assert!(
        locked(&rig.roots.opened)
            .iter()
            .any(|r| r.name == roots::WS_INIT && r.ended)
    );
}

#[test]
fn init_fresh_config_errors_are_recorded_without_writes_or_a_second_notification() {
    let rig = init_rig();
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('M'),
        loaded(1),
        Step::Do(Box::new(|| rig.files.put(CONFIG_PATH, b"[[broken"))),
        press('i'),
        loaded(2),
        Step::Snap,
        press('q'),
        press('L'),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    let snaps = &ran.seen.snaps;
    assert!(
        snaps[0].contains("ws init failed") && snaps[0].contains("config.toml"),
        "{}",
        snaps[0]
    );
    assert!(snaps[0].contains("See the Log tab") && !snaps[0].contains("Press L for log"));
    assert_eq!(
        snaps[1]
            .lines()
            .filter(|line| line.starts_with("00:00:00  AgentMatrixScreen.ws_init"))
            .count(),
        1,
        "{}",
        snaps[1]
    );
    assert!(snaps[1].contains("AgentMatrixScreen.open"));
    assert!(rig.files.writes().is_empty());
}

#[test]
fn init_reports_clone_and_standalone_refusals_as_one_failure_each() {
    for (config, repo, target) in [
        (
            "[[project_repository]]\nname='api'\nurl='remote'\n",
            "[api]",
            "projects/ failed",
        ),
        (
            "[[standalone_repository]]\nname='rev'\nurl='wrong'\n",
            "[rev]",
            "standalone/ failed",
        ),
    ] {
        let rig = init_rig();
        let ran = rig.run(vec![
            Step::Wait(WORKSPACE),
            press('M'),
            loaded(1),
            Step::Do(Box::new(|| rig.files.put(CONFIG_PATH, config.as_bytes()))),
            press('i'),
            loaded(2),
            Step::Snap,
            press('q'),
            press('L'),
            Step::Snap,
            Step::Key(ctrl('q')),
        ]);
        ran.success();
        let snaps = &ran.seen.snaps;
        assert!(
            snaps[0].contains("ws init failed")
                && snaps[0].contains(repo)
                && snaps[0].contains(target),
            "{}",
            snaps[0]
        );
        if repo == "[api]" {
            assert!(snaps[0].contains("^["));
        }
        assert_eq!(
            snaps[1]
                .lines()
                .filter(|line| line.starts_with("00:00:00  AgentMatrixScreen.ws_init"))
                .count(),
            1,
            "{}",
            snaps[1]
        );
    }
}

#[test]
fn init_discards_reconciliation_warnings_after_the_view_closes() {
    let rig = init_rig();
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('M'),
        loaded(1),
        Step::Do(Box::new(|| {
            rig.files.put("/ws/rev/agents/bad.md", b"not an agent")
        })),
        press('i'),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        press('q'),
        Step::Do(Box::new(|| rig.gate.open())),
        Step::Wait(COMPLETE),
        press('q'),
    ]);
    ran.success();
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
}

#[test]
fn accepted_session_init_discards_both_record_and_notice_bytes() {
    let rig = Rig::new();
    let screen = Stub::new(|screen, work| {
        if !std::mem::replace(&mut screen.begun, true) {
            work.start_mutating(SESSION, WorkKind::Init, roots::WS_INIT, |_, out| {
                diagnostics::record(
                    out.err,
                    out.log,
                    &diagnostics::Record {
                        level: Level::Warning,
                        origin: "test",
                        message: "warning",
                        only_when_switched: false,
                    },
                );
                diagnostics::notice(out.err, "notice");
                work::Outcome::Init(agents::init::InitEnd::Complete)
            });
        }
        Transition::Stay
    });
    let ran = rig.run_with(
        vec![Step::Wait(COMPLETE), Step::Key(ctrl('q'))],
        &mut default_test_keymap(),
        |_| Box::new(screen),
    );
    ran.success();
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
}

#[test]
fn init_can_run_again_after_failure_and_a_later_open_only_loads_once() {
    let rig = init_rig();
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('M'),
        loaded(1),
        Step::Do(Box::new(|| rig.files.put(CONFIG_PATH, b"[[broken"))),
        press('i'),
        loaded(2),
        Step::Wait("ws init failed"),
        Step::Do(Box::new(|| {
            rig.files
                .put(CONFIG_PATH, b"[[standalone_repository]]\nname='rev'\n")
        })),
        press('i'),
        loaded(3),
        Step::Wait(COMPLETE),
        press('q'),
        press('M'),
        loaded(4),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(
        ran.seen.snaps[0]
            .lines()
            .any(|line| line.contains("review") && !line.contains("[missing]"))
    );
    let roots = locked(&rig.roots.opened);
    assert_eq!(
        roots
            .iter()
            .filter(|r| r.name == roots::LOAD_AGENT_MATRIX)
            .count(),
        4
    );
    assert_eq!(roots.iter().filter(|r| r.name == roots::WS_INIT).count(), 2);
}

#[test]
fn failed_init_restarts_the_notification_window_even_after_a_recent_config_notice() {
    let rig = init_rig();
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('M'),
        loaded(1),
        Step::Do(Box::new(|| rig.files.put(CONFIG_PATH, b"[[broken"))),
        press('r'),
        loaded(2),
        Step::Snap,
        Step::Do(Box::new(|| rig.host.sleep(Duration::from_secs(20)))),
        press('i'),
        loaded(3),
        Step::Snap,
        // The original stamp has expired, but the init notice is only 11 seconds old.
        Step::Do(Box::new(|| rig.host.sleep(Duration::from_secs(11)))),
        press('r'),
        loaded(4),
        Step::Snap,
        Step::Do(Box::new(|| rig.host.sleep(Duration::from_secs(20)))),
        press('r'),
        loaded(5),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    let snaps = &ran.seen.snaps;
    assert!(snaps[0].contains("Press L for log"));
    assert!(snaps[1].contains("ws init failed"));
    assert!(!snaps[2].contains("Press L for log"), "{}", snaps[2]);
    assert!(snaps[3].contains("Press L for log"));
}
