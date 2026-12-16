//! Overview observations through the session: what hiding and returning cancel and repeat, and what a chunk's trace
//! records.

use std::sync::atomic::Ordering;

use super::*;
use crate::trace::{PLUGIN_ATTRIBUTE, PLUGIN_OBSERVER_ATTRIBUTE, PLUGIN_OUTCOME_ATTRIBUTE};

const HOME: &str = "/home/me";
const DECLARATION: &str = "version = 1\nid = \"probe\"\n\
    [[observations]]\nid = \"mr\"\nscopes = [\"worktree\"]\ncommand = [\"/bin/sh\", \"observe.sh\"]\n\
    [[actions]]\nid = \"open\"\ntitle = \"Open\"\nkey = \"o\"\nscopes = [\"worktree\"]\nrequires = \"mr\"\n\
    mode = \"background\"\ncommand = [\"/bin/sh\", \"open.sh\"]\n";
const STATE: &str = "/ws/.winter/state.toml";
const DETAIL: &str = "in sync";
const GRID: &str = "Feature Repositories";

/// A rig with the `probe` personal plugin and, in its environment `alpha`, the checkout `api`.
fn observed_rig() -> Rig {
    let mut rig = Rig::new();
    rig.home = Some(PathBuf::from(HOME));
    rig.files.put(
        &format!("{HOME}/.config/winter/plugins/probe/winter-plugin.toml"),
        DECLARATION.as_bytes(),
    );
    rig
}

fn exchanged(rig: &Rig) -> usize {
    locked(&rig.events.exchanged).len()
}

fn processed_of(kind: WorkKind) -> usize {
    PROCESSED.with_borrow(|tickets| tickets.iter().filter(|ticket| ticket.kind == kind).count())
}

/// How many refreshes of the overview, the screen that observes, have been handled.
fn overviews() -> usize {
    PROCESSED.with_borrow(|tickets| {
        let observing = tickets.iter().find(|ticket| ticket.kind == WorkKind::Read);
        observing.map_or(0, |read| {
            tickets
                .iter()
                .filter(|ticket| ticket.kind == WorkKind::Refresh && ticket.screen == read.screen)
                .count()
        })
    })
}

fn chunks<'r>(count: usize) -> Step<'r> {
    Step::Hold(Box::new(move || processed_of(WorkKind::Read) >= count))
}

fn into_detail<'r>() -> Vec<Step<'r>> {
    vec![
        Step::Key(Key {
            code: KeyCode::Tab,
            modifiers: Modifiers::default(),
        }),
        enter(),
        Step::Wait(DETAIL),
    ]
}

#[test]
fn opening_detail_drops_the_running_reply_and_each_screen_observes_once() {
    let mut rig = observed_rig();
    rig.hold_exchange = true;
    let mut script = vec![
        Step::Wait(WORKSPACE),
        Step::Hold(Box::new(|| exchanged(&rig) == 1)),
    ];
    script.extend(into_detail());
    script.extend([
        Step::Do(Box::new(|| rig.gate.open())),
        // The overview's cancelled reply and detail's own.
        chunks(2),
        press('q'),
        Step::Wait(GRID),
        chunks(3),
        Step::Pass(Duration::from_secs(1)),
        press('4'),
        Step::Wait("Plugin probe"),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    let ran = rig.run(script);
    ran.success();
    assert_eq!(exchanged(&rig), 3);
    let cancelled = ran
        .events
        .iter()
        .filter(|event| *event == "exchange cancelled")
        .count();
    assert_eq!(cancelled, 1, "{:?}", ran.events);
    let history = &ran.seen.snaps[0];
    assert_eq!(
        // The source column clips the location.
        history.matches("Plugin probe: observe").count(),
        2,
        "detail's reply and the returned overview's were judged, not the cancelled one: {history}"
    );
}

#[test]
fn closing_detail_cancels_its_running_read() {
    let mut rig = observed_rig();
    rig.hold_exchange = true;
    let mut script = vec![
        Step::Wait(WORKSPACE),
        Step::Hold(Box::new(|| exchanged(&rig) == 1)),
    ];
    script.extend(into_detail());
    script.extend([
        Step::Hold(Box::new(|| exchanged(&rig) == 2)),
        press('q'),
        Step::Wait(GRID),
        Step::Do(Box::new(|| rig.gate.open())),
        chunks(3),
        Step::Key(ctrl('q')),
    ]);
    let ran = rig.run(script);
    ran.success();
    assert_eq!(exchanged(&rig), 3);
    let cancelled = ran
        .events
        .iter()
        .filter(|event| *event == "exchange cancelled")
        .count();
    assert_eq!(
        cancelled, 2,
        "the overview's and detail's: {:?}",
        ran.events
    );
}

#[test]
fn returning_while_a_native_refresh_runs_observes_only_when_it_is_accepted() {
    let rig = observed_rig();
    let mut script = vec![Step::Wait(WORKSPACE), chunks(1)];
    script.extend(into_detail());
    script.extend([
        chunks(2),
        Step::Do(Box::new(|| rig.hold_runs.store(true, Ordering::SeqCst))),
        Step::Pass(Duration::from_secs(31)),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        press('q'),
        Step::Wait(GRID),
        Step::Pass(Duration::from_secs(1)),
        Step::Do(Box::new(|| {
            assert_eq!(exchanged(&rig), 2, "the overview waits for its refresh");
            rig.hold_runs.store(false, Ordering::SeqCst);
            rig.gate.open();
        })),
        chunks(3),
        Step::Pass(Duration::from_secs(1)),
        Step::Key(ctrl('q')),
    ]);
    rig.run(script).success();
    assert_eq!(exchanged(&rig), 3);
}

#[test]
fn a_result_arriving_the_turn_after_another_screen_opens_observes_nothing() {
    let tab = || {
        Step::Key(Key {
            code: KeyCode::Tab,
            modifiers: Modifiers::default(),
        })
    };
    // Detail observes its own snapshot once; the Diagnostics tab observes nothing.
    for (before, open, expected) in [(vec![tab()], enter(), 2), (vec![], press('4'), 1)] {
        let rig = observed_rig();
        let ended = Mutex::new(None);
        let mut script = vec![
            Step::Wait(WORKSPACE),
            chunks(1),
            Step::Do(Box::new(|| {
                *locked(&ended) = Some(rig.roots.watch(roots::REFRESH_WORKSPACE));
                rig.hold_runs.store(true, Ordering::SeqCst);
            })),
            Step::Pass(Duration::from_secs(31)),
            Step::Do(Box::new(|| rig.gate.wait_reached())),
        ];
        script.extend(before);
        script.extend([
            // The refresh's result is waiting when the key that opens the screen is handled.
            Step::Do(Box::new(|| {
                rig.hold_runs.store(false, Ordering::SeqCst);
                rig.gate.open();
                let ended = locked(&ended).take().expect("a watched refresh");
                ended.recv_timeout(GATE_DEADLINE).expect("the refresh ends");
            })),
            open,
            Step::Pass(Duration::from_secs(1)),
            Step::Key(ctrl('q')),
        ]);
        rig.run(script).success();
        assert_eq!(overviews(), 2, "the second overview was handled");
        assert_eq!(exchanged(&rig), expected);
    }
}

#[test]
fn returning_after_a_failed_native_refresh_observes_nothing() {
    let rig = observed_rig();
    let mut script = vec![Step::Wait(WORKSPACE), chunks(1)];
    script.extend(into_detail());
    script.extend([
        Step::Do(Box::new(|| rig.files.put(STATE, b"[[broken"))),
        Step::Pass(Duration::from_secs(31)),
        Step::Hold(Box::new(|| overviews() >= 2)),
        // The overview's first batch, then detail's on each of its two refreshes.
        chunks(3),
        press('q'),
        // The failure's notice covers the stale mark until it expires, before the next poll.
        Step::Pass(Duration::from_secs(20)),
        Step::Wait("stale since"),
        Step::Key(ctrl('q')),
    ]);
    rig.run(script).success();
    assert_eq!(exchanged(&rig), 3);
}

#[test]
fn an_empty_observation_launches_nothing() {
    let mut rig = observed_rig();
    rig.reply = br#"{"items":[{"ref":"r0","empty":true}]}"#;
    let script = vec![
        Step::Wait(WORKSPACE),
        chunks(1),
        Step::Key(Key {
            code: KeyCode::Tab,
            modifiers: Modifiers::default(),
        }),
        press('o'),
        Step::Pass(Duration::from_secs(1)),
        Step::Key(ctrl('q')),
    ];
    let ran = rig.run(script);
    ran.success();
    assert_eq!(exchanged(&rig), 1);
    assert_eq!(
        locked(&rig.events.exchanged)[0].argv,
        ["/bin/sh", "observe.sh"]
    );
    assert!(locked(&rig.events.launched).is_empty());
}

#[test]
fn a_stalled_observer_holds_up_neither_keys_nor_drawing() {
    let mut rig = observed_rig();
    rig.hold_exchange = true;
    let script = vec![
        Step::Wait(WORKSPACE),
        Step::Hold(Box::new(|| exchanged(&rig) == 1)),
        press('t'),
        Step::Wait(COLUMNS),
        press('t'),
        Step::Wait("repos-as-rows"),
        Step::Do(Box::new(|| assert_eq!(processed_of(WorkKind::Read), 0))),
        press('q'),
    ];
    let ran = rig.run(script);
    ran.success();
    assert_eq!(exchanged(&rig), 1);
}

/// The attributes of the one observation root of a session whose observer answers `answer` with a private target.
fn traced_observation(
    answer: crate::programs::Outcome,
) -> (Vec<(&'static str, String)>, Vec<Sent>) {
    let mut rig = observed_rig();
    rig.answer = answer;
    rig.reply = b"{\"items\":[{\"ref\":\"r0\",\"spans\":[{\"text\":\"!482\",\"tone\":\"accent\"}],\
        \"target\":{\"url\":\"https://private.example\"}}]}";
    rig.roots.context = Some(("00-observed-observed-01".into(), None));
    let ran = rig.run(vec![Step::Wait(WORKSPACE), chunks(1), press('q')]);
    ran.success();
    let roots = locked(&rig.roots.opened);
    let mine: Vec<_> = roots
        .iter()
        .filter(|root| root.name == roots::PLUGIN_OBSERVATION)
        .collect();
    assert_eq!(mine.len(), 1, "one root for one chunk");
    assert!(mine[0].ended);
    assert_eq!(mine[0].operations, ["plugin observation"]);
    let sent = locked(&rig.events.exchanged).clone();
    (mine[0].attributes.clone(), sent)
}

#[test]
fn a_chunk_runs_under_its_own_root_which_records_ids_and_outcome_and_no_value() {
    for (answer, outcome) in [
        (crate::programs::Outcome::Success, "succeeded"),
        (crate::programs::Outcome::Exit(Exit::Code(3)), "failed"),
        (crate::programs::Outcome::Cancelled, "cancelled"),
    ] {
        let (attributes, sent) = traced_observation(answer);

        for (key, value) in [
            (PLUGIN_ATTRIBUTE, "probe"),
            (PLUGIN_OBSERVER_ATTRIBUTE, "mr"),
            (PLUGIN_OUTCOME_ATTRIBUTE, outcome),
        ] {
            assert!(
                attributes.contains(&(key, value.to_owned())),
                "{key}={value} in {attributes:?}"
            );
        }
        let errors: Vec<_> = attributes
            .iter()
            .filter(|(key, _)| *key == "error.type")
            .map(|(_, value)| value.as_str())
            .collect();
        let expected: &[&str] = if outcome == "succeeded" {
            &[]
        } else {
            &[outcome]
        };
        assert_eq!(errors, expected);
        for (key, value) in &attributes {
            for private in ["/ws", "observe.sh", "!482", "private", "{"] {
                assert!(!value.contains(private), "{key}={value}");
            }
        }
        assert!(
            sent[0]
                .env
                .contains(&("TRACEPARENT".into(), "00-observed-observed-01".into()))
        );
    }
}

const LINKED: &[u8] = br#"{"items":[{"ref":"r0","spans":[{"text":"MR42","tone":"accent"}],"target":{"token":"private42"}}]}"#;

fn linked() -> Rig {
    let mut rig = observed_rig();
    rig.reply = LINKED;
    rig
}

fn grid<'r>() -> Step<'r> {
    Step::Key(Key {
        code: KeyCode::Tab,
        modifiers: Modifiers::default(),
    })
}

fn actions(rig: &Rig) -> Vec<serde_json::Value> {
    locked(&rig.events.exchanged)
        .iter()
        .map(|sent| serde_json::from_str::<serde_json::Value>(&sent.request).unwrap())
        .filter(|request| request["kind"] == "action")
        .collect()
}

#[test]
fn linked_actions_follow_subject_owner_and_scope_on_both_screens() {
    use serde_json::{Value, json};
    let mut rig = observed_rig();
    rig.files.put(CONFIG_PATH, format!("{CONFIG}[[project_repository]]\nname='web'\n[tui.dashboard]\nlayout='repos-as-columns'\n").as_bytes());
    for path in ["/ws/projects/web/.git", "/ws/alpha/web/.git"] {
        rig.files.put(path, b"gitdir: /elsewhere\n");
    }
    let both = DECLARATION.replace("[\"worktree\"]", "[\"environment\",\"worktree\"]");
    for (name, key) in [("probe", "o"), ("other", "O")] {
        let manifest = both
            .replace("probe", name)
            .replace("key = \"o\"", &format!("key = \"{key}\""));
        rig.files.put(
            &format!("{HOME}/.config/winter/plugins/{name}/winter-plugin.toml"),
            manifest.as_bytes(),
        );
    }
    rig.events.reply_for = Some(|call| {
        let request: Value = serde_json::from_slice(call.request).unwrap();
        let owner = call.cwd.file_name().unwrap().to_str().unwrap();
        let items:Vec<_> = request["items"].as_array().into_iter().flatten().map(|item| {
            let name = item["selection"]["repository"]["name"].as_str().unwrap_or("env");
            json!({"ref":item["ref"],"spans":[{"text":name,"tone":"normal"}],"target":{"token":format!("private-{owner}-{name}")}})
        }).collect();
        json!({"items":items}).to_string().into_bytes()
    });
    let pause = || Step::Pass(Duration::from_secs(6));
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        chunks(2),
        grid(),
        press('o'),
        Step::Wait("Open succeeded"),
        pause(),
        press('l'),
        press('o'),
        Step::Wait("Open succeeded"),
        pause(),
        press('l'),
        press('O'),
        Step::Wait("Open succeeded"),
        pause(),
        enter(),
        chunks(4),
        press('o'),
        Step::Wait("Open succeeded"),
        pause(),
        Step::Key(Key {
            code: KeyCode::Up,
            modifiers: Modifiers::default(),
        }),
        press('O'),
        Step::Wait("Open succeeded"),
        press('4'),
        Step::Snap,
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    let sent = actions(&rig);
    let tokens: Vec<_> = sent
        .iter()
        .map(|request| request["target"]["token"].as_str().unwrap())
        .collect();
    assert_eq!(
        tokens,
        [
            "private-probe-env",
            "private-probe-api",
            "private-other-web",
            "private-probe-web",
            "private-other-api"
        ]
    );
    assert_eq!(sent[0]["selection"]["scope"], "environment");
    assert!(!ran.stderr.contains("private-"));
    assert!(
        ran.seen
            .screens
            .iter()
            .all(|frame| !frame.contains("private-"))
    );
    assert!(
        locked(&rig.roots.opened)
            .iter()
            .flat_map(|root| &root.attributes)
            .all(|(_, value)| !value.contains("private-"))
    );
}

#[test]
fn clipping_refuses_until_detail_presents_the_whole_observation() {
    let mut rig = linked();
    rig.reply = br#"{"items":[{"ref":"r0","spans":[{"text":"MR42abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzEND","tone":"accent"}],"target":{"token":"private42"}}]}"#;
    rig.run(vec![
        Step::Wait("MR42"),
        grid(),
        press('o'),
        Step::Wait("fully visible"),
        enter(),
        Step::Wait("END"),
        press('o'),
        Step::Wait("Open succeeded"),
        Step::Key(ctrl('q')),
    ])
    .success();
    let sent = actions(&rig);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["target"]["token"], "private42");
}

#[test]
fn changes_during_confirmation_revoke_even_if_the_next_frame_is_identical() {
    for change in [press('r'), Step::Resize, press('4')] {
        let rig = linked();
        rig.run(vec![
            Step::Wait("MR42"),
            grid(),
            Step::Do(Box::new(|| rig.hold_runs.store(true, Ordering::SeqCst))),
            press('o'),
            Step::Do(Box::new(|| rig.gate.wait_reached())),
            change,
            Step::Do(Box::new(|| {
                rig.hold_runs.store(false, Ordering::SeqCst);
                rig.gate.open();
            })),
            Step::Hold(Box::new(|| processed_of(WorkKind::PluginAction) > 0)),
            Step::Key(ctrl('q')),
        ])
        .success();
        assert!(actions(&rig).is_empty());
    }
}

#[test]
fn branch_change_before_confirmation_refuses_but_after_dispatch_cannot_retarget() {
    for before in [true, false] {
        let mut rig = linked();
        rig.events.hold_action = !before;
        rig.events.reply_for = Some(|exchange| {
            let request: serde_json::Value = serde_json::from_slice(exchange.request).unwrap();
            if request["items"][0]["selection"]["repository"]["branch"] == "other" {
                br#"{"items":[{"ref":"r0","spans":[{"text":"MR99","tone":"accent"}],"target":{"token":"replacement"}}]}"#.to_vec()
            } else {
                LINKED.to_vec()
            }
        });
        let mut script = vec![Step::Wait("MR42"), grid()];
        let change = Step::Do(Box::new(|| {
            rig.events.branch_changed.store(true, Ordering::SeqCst)
        }));
        if before {
            script.extend([change, press('o'), Step::Wait("selection is stale")]);
        } else {
            script.extend([
                press('o'),
                Step::Hold(Box::new(|| !actions(&rig).is_empty())),
                change,
                Step::Resize,
                press('r'),
                Step::Wait("MR99"),
                Step::Do(Box::new(|| rig.gate.open())),
                Step::Wait("Open succeeded"),
            ]);
        }
        script.push(press('q'));
        rig.run(script).success();
        let sent = actions(&rig);
        assert_eq!(sent.len(), usize::from(!before));
        if !before {
            assert_eq!(sent[0]["target"]["token"], "private42");
        }
    }
}

#[test]
fn a_held_key_cannot_claim_a_reply_accepted_before_its_due_turn_redraws() {
    let mut rig = linked();
    rig.hold_exchange = true;
    let longer = DECLARATION
        .split_once("[[actions]]")
        .unwrap()
        .1
        .replace("\"open\"", "\"longer\"")
        .replace("\"o\"", "\"oo\"");
    rig.files.put(
        &format!("{HOME}/.config/winter/plugins/probe/winter-plugin.toml"),
        format!("{DECLARATION}[[actions]]{longer}").as_bytes(),
    );
    let ended = rig.roots.watch(roots::PLUGIN_OBSERVATION);
    let held = &rig;
    rig.run(vec![
        Step::Wait("probe:~"),
        grid(),
        press('o'),
        Step::Do(Box::new(move || {
            held.gate.open();
            ended
                .recv_timeout(GATE_DEADLINE)
                .expect("reply queued before the next receive");
            held.host.sleep(Duration::from_secs(2));
        })),
        chunks(1),
        Step::Wait("fully visible"),
        Step::Wait("MR42"),
        Step::Do(Box::new(|| assert!(actions(&rig).is_empty()))),
        press('o'),
        Step::Pass(Duration::from_secs(2)),
        Step::Wait("Open succeeded"),
        press('q'),
    ])
    .success();
    assert_eq!(actions(&rig).len(), 1);
}

#[test]
fn missing_and_partially_covered_dependencies_are_unbound_even_with_a_visible_target() {
    for declaration in [
        DECLARATION.replace("requires = \"mr\"", "requires = \"unknown\""),
        DECLARATION.replace(
            "scopes = [\"worktree\"]\nrequires",
            "scopes = [\"worktree\", \"environment\"]\nrequires",
        ),
    ] {
        let rig = linked();
        rig.files.put(
            &format!("{HOME}/.config/winter/plugins/probe/winter-plugin.toml"),
            declaration.as_bytes(),
        );
        let ran = rig.run(vec![
            Step::Wait("unbound"),
            Step::Pass(Duration::from_secs(15)),
            Step::Wait("MR42"),
            grid(),
            Step::Snap,
            press('o'),
            Step::Pass(Duration::from_secs(1)),
            press('q'),
        ]);
        ran.success();
        assert!(!ran.seen.snaps[0].contains("probe: Open"));
        assert!(actions(&rig).is_empty());
    }
}

#[test]
fn a_live_shrink_before_the_resize_event_refuses_background_dispatch() {
    let rig = linked();
    rig.run(vec![
        Step::Wait("MR42"),
        grid(),
        Step::Do(Box::new(|| rig.hold_runs.store(true, Ordering::SeqCst))),
        press('o'),
        Step::Do(Box::new(|| {
            rig.gate.wait_reached();
            rig.events.smaller_viewport.store(true, Ordering::SeqCst);
            rig.gate.open();
        })),
        Step::Hold(Box::new(|| processed_of(WorkKind::PluginAction) > 0)),
        // No resize event is delivered. Inspect the typed outcome below rather
        // than relying on how the refusal notice wraps at 36 columns.
        press('q'),
    ])
    .success();
    assert!(actions(&rig).is_empty());
    assert!(locked(&rig.events.lent).is_empty());
    assert!(locked(&rig.roots.opened).iter().any(|root| {
        root.name == roots::PLUGIN_ACTION
            && root
                .attributes
                .contains(&(PLUGIN_OUTCOME_ATTRIBUTE, "stale".into()))
    }));
}

#[test]
fn terminal_permission_is_checked_before_lending_the_request() {
    for (resize, pending) in [(false, false), (true, false), (true, true)] {
        let rig = linked();
        rig.files.put(
            &format!("{HOME}/.config/winter/plugins/probe/winter-plugin.toml"),
            DECLARATION.replace("background", "terminal").as_bytes(),
        );
        let mut script = vec![
            Step::Wait("MR42"),
            grid(),
            Step::Do(Box::new(|| rig.hold_runs.store(true, Ordering::SeqCst))),
            press('o'),
            Step::Do(Box::new(|| rig.gate.wait_reached())),
        ];
        if pending {
            script.push(Step::Do(Box::new(|| {
                rig.events.smaller_viewport.store(true, Ordering::SeqCst)
            })));
        } else if resize {
            script.push(Step::Resize);
        }
        script.extend([
            Step::Do(Box::new(|| rig.gate.open())),
            Step::Hold(Box::new(|| processed_of(WorkKind::PluginAction) > 0)),
        ]);
        if resize && !pending {
            script.push(Step::Wait("observation changed"));
        }
        script.push(press('q'));
        rig.run(script).success();
        let lent = locked(&rig.events.lent);
        assert_eq!(lent.len(), usize::from(!resize));
        assert_eq!(locked(&rig.events.launched).len(), lent.len());
        if !resize {
            let request: serde_json::Value = serde_json::from_slice(&lent[0]).unwrap();
            assert_eq!(request["target"]["token"], "private42");
        }
    }
}

#[test]
fn a_broken_prefix_starts_a_fresh_visibility_interval_even_for_a_new_hold() {
    for shortcut in ["o", "op"] {
        let mut rig = linked();
        rig.hold_exchange = true;
        let declaration = DECLARATION.replace("key = \"o\"", &format!("key = \"{shortcut}\""));
        rig.files.put(
            &format!("{HOME}/.config/winter/plugins/probe/winter-plugin.toml"),
            format!(
                "{declaration}{}",
                r#"
[[actions]]
id = "unrelated"
title = "Other"
key = "zz"
scopes = ["worktree"]
mode = "background"
command = ["other"]
"#
            )
            .as_bytes(),
        );
        let mut script = vec![
            Step::Wait("probe:~"),
            grid(),
            press('z'),
            Step::Do(Box::new(|| rig.gate.open())),
            Step::Wait("MR42"),
        ];
        script.extend(shortcut.chars().map(press));
        script.extend([Step::Wait("Open succeeded"), press('q')]);
        rig.run(script).success();
        let sent = actions(&rig);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["target"]["token"], "private42");
    }
}

#[test]
fn clipping_only_trailing_spaces_still_refuses_the_action() {
    let mut rig = linked();
    rig.reply = br#"{"items":[{"ref":"r0","spans":[{"text":"MR42                                                            ","tone":"accent"}],"target":{"token":"private42"}}]}"#;
    let ran = rig.run(vec![
        Step::Wait("MR42"),
        grid(),
        Step::Snap,
        press('o'),
        Step::Wait("fully visible"),
        press('q'),
    ]);
    ran.success();
    assert!(
        ran.seen.snaps[0]
            .lines()
            .any(|line| line.contains("MR42") && line.contains('…'))
    );
    assert!(actions(&rig).is_empty());
}

#[test]
fn a_separator_used_to_wrap_detail_is_not_clipping() {
    let mut rig = linked();
    rig.reply = br#"{"items":[{"ref":"r0","spans":[{"text":"MR42 abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz END","tone":"accent"}],"target":{"token":"private42"}}]}"#;
    rig.run(vec![
        Step::Wait("MR42"),
        grid(),
        enter(),
        Step::Wait("END"),
        press('o'),
        Step::Wait("Open succeeded"),
        Step::Key(ctrl('q')),
    ])
    .success();
    let sent = actions(&rig);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["target"]["token"], "private42");
}

#[test]
fn detail_accepts_a_joined_emoji_split_across_like_styled_spans() {
    let mut rig = linked();
    rig.reply = r#"{"items":[{"ref":"r0","spans":[{"text":"MR42 👩‍","tone":"accent"},{"text":"💻 abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz END","tone":"accent"}],"target":{"token":"private42"}}]}"#.as_bytes();
    let ran = rig.run(vec![
        Step::Wait("MR42"),
        grid(),
        enter(),
        Step::Wait("END"),
        Step::Snap,
        press('o'),
        Step::Wait("Open succeeded"),
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(ran.seen.snaps[0].contains("👩‍💻"));
    let sent = actions(&rig);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["target"]["token"], "private42");
}

#[test]
fn unread_resize_round_trip_revokes_both_modes_even_behind_a_key() {
    for mode in ["background", "terminal"] {
        let rig = linked();
        rig.files.put(
            &format!("{HOME}/.config/winter/plugins/probe/winter-plugin.toml"),
            DECLARATION.replace("background", mode).as_bytes(),
        );
        rig.run(vec![
            Step::Wait("MR42"),
            grid(),
            Step::Do(Box::new(|| rig.hold_runs.store(true, Ordering::SeqCst))),
            press('o'),
            Step::Do(Box::new(|| {
                rig.gate.wait_reached();
                // The port is back at SIZE but both resize events are still queued.
                locked(&rig.events.pending_input).extend([
                    TerminalEvent::Key(key('t')),
                    TerminalEvent::Resize,
                    TerminalEvent::Resize,
                ]);
                rig.gate.open();
            })),
            Step::Hold(Box::new(|| processed_of(WorkKind::PluginAction) > 0)),
            Step::Wait("observation changed"),
            Step::Wait(COLUMNS),
            press('q'),
        ])
        .success();
        assert!(actions(&rig).is_empty());
        assert!(locked(&rig.events.lent).is_empty());
    }
}

#[test]
fn checkout_during_viewport_authorization_refuses_both_modes_before_request_delivery() {
    for mode in ["background", "terminal"] {
        let rig = linked();
        rig.files.put(
            &format!("{HOME}/.config/winter/plugins/probe/winter-plugin.toml"),
            DECLARATION.replace("background", mode).as_bytes(),
        );
        let ran = rig.run(vec![
            Step::Wait("MR42"),
            grid(),
            Step::Do(Box::new(|| {
                rig.events
                    .checkout_at_viewport_check
                    .store(true, Ordering::SeqCst)
            })),
            press('o'),
            Step::Hold(Box::new(|| processed_of(WorkKind::PluginAction) > 0)),
            Step::Snap,
            press('q'),
        ]);
        ran.success();
        assert!(rig.events.branch_changed.load(Ordering::SeqCst));
        assert!(actions(&rig).is_empty(), "{mode} delivered a request");
        assert!(locked(&rig.events.lent).is_empty());
        assert!(locked(&rig.events.launched).is_empty());
        assert_eq!(exchanged(&rig), 1, "only the original observer ran");
        assert!(ran.seen.snaps[0].contains("selection is stale"));
    }
}
