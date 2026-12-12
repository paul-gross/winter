//! End-to-end matrix refreshes over the session's in-memory ports.

use super::*;
use crate::Vendor;
use crate::agent_models::matrix;
use crate::diagnostics::Diagnostics;
use crate::harness::agents::serialize;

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
