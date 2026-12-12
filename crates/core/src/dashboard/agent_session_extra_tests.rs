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
