//! Background plugin actions through the session: capture at the keypress, admission, validation, one launch, and
//! one attributed completion at session scope.

use serde_json::Value;

use super::*;
use crate::files::WriteFiles;
use crate::programs::{Outcome as Answer, Refusal as Declined};
use crate::trace::{
    PLUGIN_ACTION_ATTRIBUTE, PLUGIN_ATTRIBUTE, PLUGIN_OUTCOME_ATTRIBUTE, PLUGIN_SCOPE_ATTRIBUTE,
};

const PROBE_DIR: &str = "/home/me/.config/winter/plugins/probe";

fn probe_declaration() -> String {
    let action = |id: &str, key: &str, scopes: &str, mode: &str| {
        format!(
            "[[actions]]\nid = \"{id}\"\ntitle = \"Title {id}\"\nkey = \"{key}\"\nscopes = [{scopes}]\nmode = \"{mode}\"\ncommand = [\"/bin/sh\", \"{id}.sh\", \"$SECRET_ARG\"]\n"
        )
    };
    [
        "version = 1\nid = \"probe\"\n".to_owned(),
        action("open", "o", "\"worktree\", \"standalone\"", "background"),
        action("diff", "D", "\"environment\"", "background"),
        action("yank", "yp", "\"worktree\", \"standalone\"", "background"),
        action("term", "T", "\"worktree\", \"standalone\"", "terminal"),
    ]
    .concat()
}

/// A rig with the `probe` personal plugin and, in its environment `alpha`, the checkout `api`.
fn probe_rig() -> Rig {
    let mut rig = Rig::new();
    rig.home = Some(PathBuf::from(HOME));
    rig.files.put(
        &format!("{PROBE_DIR}/winter-plugin.toml"),
        probe_declaration().as_bytes(),
    );
    rig
}

fn sent(rig: &Rig) -> Vec<Sent> {
    locked(&rig.events.exchanged).clone()
}

fn json(sent: &Sent) -> Value {
    serde_json::from_str(&sent.request).expect("a JSON request")
}

fn tab<'r>() -> Step<'r> {
    Step::Key(Key {
        code: KeyCode::Tab,
        modifiers: Modifiers::default(),
    })
}

/// Moves the overview to the grid's worktree cell.
fn on_the_worktree<'r>() -> Vec<Step<'r>> {
    vec![Step::Wait("api"), tab()]
}

const OPENED: &str = "Title open succeeded";

#[test]
fn the_worktree_the_environment_and_the_yank_each_send_their_exact_scoped_request_once() {
    let rig = probe_rig();
    let mut script = on_the_worktree();
    script.extend([
        press('o'),
        Step::Wait(OPENED),
        press('y'),
        Step::Snap,
        press('p'),
        Step::Wait("Title yank succeeded"),
        Step::Snap,
        press('t'),
        press('h'),
        press('D'),
        Step::Wait("Title diff succeeded"),
        Step::Snap,
        press('q'),
    ]);
    let ran = rig.run(script);
    ran.success();
    let sent = sent(&rig);
    assert_eq!(sent.len(), 3, "{sent:?}");
    for (one, id) in sent.iter().zip(["open", "yank", "diff"]) {
        assert_eq!(
            one.argv,
            ["/bin/sh", &format!("{id}.sh"), "$SECRET_ARG"],
            "the argument vector is literal"
        );
        assert_eq!(one.cwd, Path::new(PROBE_DIR));
        let request = json(one);
        assert_eq!(request["kind"], "action");
        assert_eq!(request["id"], id);
        assert_eq!(request["version"], 1);
        assert_eq!(request["workspace"]["root"], "/ws");
    }
    for one in &sent[..2] {
        let request = json(one);
        assert_eq!(request["selection"]["scope"], "worktree");
        assert_eq!(request["selection"]["repository"]["name"], "api");
        assert_eq!(request["selection"]["repository"]["path"], "/ws/alpha/api");
        assert_eq!(request["selection"]["environment"]["name"], "alpha");
    }
    let request = json(&sent[2]);
    assert_eq!(request["selection"]["scope"], "environment");
    assert!(request["selection"].get("repository").is_none());
    let members = request["selection"]["environment"]["worktrees"]
        .as_array()
        .expect("the worktrees of the environment");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["path"], "/ws/alpha/api");
    assert!(
        last_row(&ran.seen.snaps[0]).contains("p probe: Title yank"),
        "the footer shows the continuation after y: {}",
        last_row(&ran.seen.snaps[0])
    );
    for screen in &ran.seen.screens {
        assert!(
            !screen.contains("/secret/reply") && !screen.contains("/ws/alpha/api"),
            "{screen}"
        );
    }
}

#[test]
fn a_refresh_never_dispatches_a_plugin_action() {
    let rig = probe_rig();
    let mut script = on_the_worktree();
    script.extend([
        press('r'),
        Step::Pass(Duration::from_secs(31)),
        press('r'),
        Step::Pass(Duration::from_secs(31)),
        press('q'),
    ]);
    rig.run(script).success();
    assert!(sent(&rig).is_empty());
}

#[test]
fn a_running_action_holds_the_slot_until_it_is_reaped_and_a_second_is_refused_as_busy() {
    let mut rig = probe_rig();
    rig.hold_exchange = true;
    let mut script = on_the_worktree();
    script.extend([
        press('o'),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        press('o'),
        Step::Wait("Wait for the current workspace operation to finish"),
        Step::Do(Box::new(|| rig.gate.open())),
        Step::Wait(OPENED),
        press('q'),
    ]);
    rig.run(script).success();
    assert_eq!(sent(&rig).len(), 1, "the refused key queued nothing");
}

#[test]
fn a_reconciliation_that_runs_refuses_the_action_as_busy_and_starts_nothing() {
    let mut rig = Rig::over(
        MemoryFiles::default()
            .with(
                CONFIG_PATH,
                b"[[standalone_repository]]\nname = 'rev'\ncmd = ['setup']\n",
            )
            .with("/ws/rev/winter-ext.toml", b"prefix = 'kit'\n")
            .with(
                &format!("{PROBE_DIR}/winter-plugin.toml"),
                probe_declaration().as_bytes(),
            ),
    );
    rig.home = Some(PathBuf::from(HOME));
    rig.behaviour = Behaviour::Init;
    let ran = rig.run(vec![
        Step::Wait(WORKSPACE),
        press('3'),
        Step::Hold(Box::new(|| matrix_processed(1))),
        press('I'),
        Step::Wait("Running winter-workspace setup…"),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        press('1'),
        press('j'),
        Step::Snap,
        press('o'),
        Step::Wait("Wait for the current workspace operation to finish"),
        Step::Do(Box::new(|| rig.gate.open())),
        Step::Key(ctrl('q')),
    ]);
    ran.success();
    assert!(sent(&rig).is_empty());
    assert!(
        ran.seen.snaps[0].contains("o probe: Title open"),
        "{}",
        ran.seen.snaps[0]
    );
}

#[test]
fn the_completion_is_reported_once_after_the_initiating_screen_has_popped() {
    let mut rig = probe_rig();
    rig.hold_exchange = true;
    let mut script = on_the_worktree();
    script.extend([
        enter(),
        Step::Wait("in sync"),
        press('o'),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        press('q'),
        Step::Wait("Feature Repositories"),
        Step::Do(Box::new(|| rig.gate.open())),
        Step::Wait(OPENED),
        Step::Snap,
        Step::Pass(Duration::from_secs(1)),
        press('q'),
    ]);
    let ran = rig.run(script);
    ran.success();
    assert_eq!(sent(&rig).len(), 1);
    let shown = &ran.seen.snaps[0];
    assert_eq!(shown.matches(OPENED).count(), 1, "{shown}");
    assert!(shown.contains("probe"), "attributed to the plugin: {shown}");
}

#[test]
fn a_selection_gone_stale_after_capture_is_refused_before_anything_launches() {
    let rig = probe_rig();
    let mut script = on_the_worktree();
    script.extend([
        Step::Do(Box::new(|| {
            rig.files.remove(Path::new("/ws/alpha/api/.git")).unwrap();
        })),
        press('o'),
        Step::Wait("the selection is stale"),
        press('q'),
    ]);
    rig.run(script).success();
    assert!(sent(&rig).is_empty(), "nothing was launched");
}

#[test]
fn a_plugin_that_moved_asks_for_a_restart_and_launches_nothing() {
    let rig = probe_rig();
    let mut script = on_the_worktree();
    script.extend([
        Step::Do(Box::new(|| {
            rig.files
                .remove(Path::new(&format!("{PROBE_DIR}/winter-plugin.toml")))
                .unwrap();
        })),
        press('o'),
        Step::Wait("restart the dashboard"),
        press('q'),
    ]);
    rig.run(script).success();
    assert!(sent(&rig).is_empty());
}

fn history_after(rig: &Rig, answer: &'static str) -> Ran {
    let mut script = on_the_worktree();
    script.extend([
        press('o'),
        Step::Wait(answer),
        Step::Snap,
        press('t'),
        Step::Snap,
        press('4'),
        Step::Wait("Plugin probe"),
        Step::Snap,
        press('q'),
    ]);
    rig.run(script)
}

#[test]
fn a_failed_child_is_an_error_notice_and_a_history_record_without_argv_request_or_output() {
    let mut rig = probe_rig();
    rig.answer = Answer::Exit(Exit::Code(3));
    let ran = history_after(&rig, "exited with status 3");
    ran.success();
    assert_eq!(sent(&rig).len(), 1);
    let [notice, moved, history] = ran.seen.snaps.as_slice() else {
        panic!("{:?}", ran.seen.snaps);
    };
    assert!(notice.contains("Title open failed"), "{notice}");
    assert_ne!(notice, moved, "the focus is unchanged and navigation works");
    assert!(history.contains("Plugin probe"), "{history}");
    assert!(history.contains("exited with status 3"), "{history}");
    for screen in &ran.seen.screens {
        for private in [
            "$SECRET_ARG",
            "open.sh",
            "/bin/sh",
            "/ws/alpha/api",
            "/secret",
        ] {
            assert!(!screen.contains(private), "{private} in {screen}");
        }
    }
}

#[test]
fn a_cancelled_exchange_is_reported_as_cancelled_never_as_success() {
    let mut rig = probe_rig();
    rig.answer = Answer::Cancelled;
    let mut script = on_the_worktree();
    script.extend([
        press('o'),
        Step::Wait("was cancelled before it ended"),
        press('4'),
        Step::Snap,
        press('q'),
    ]);
    let ran = rig.run(script);
    ran.success();
    assert!(
        ran.seen
            .screens
            .iter()
            .all(|screen| !screen.contains(OPENED)),
        "never reported as success"
    );
    assert!(
        ran.seen.snaps[0].contains("No errors captured"),
        "{}",
        ran.seen.snaps[0]
    );
}

#[test]
fn a_refused_launch_reports_its_typed_reason() {
    let mut rig = probe_rig();
    rig.answer = Answer::Refused(Declined::Unsupported);
    let mut script = on_the_worktree();
    script.extend([
        press('o'),
        Step::Wait("this host cannot run plugin programs"),
        press('q'),
    ]);
    rig.run(script).success();
}

#[test]
fn a_terminal_action_is_unsupported_and_starts_nothing() {
    let rig = probe_rig();
    let mut script = on_the_worktree();
    script.extend([
        press('T'),
        Step::Wait("Title term (worktree scope)"),
        Step::Snap,
        press('q'),
    ]);
    let ran = rig.run(script);
    ran.success();
    assert!(sent(&rig).is_empty());
    let notice = &ran.seen.snaps[0];
    for word in ["terminal", "not supported", "nothing was started"] {
        let flat = notice.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains(word) || word.split(' ').all(|w| flat.contains(w)),
            "{word}: {notice}"
        );
    }
}

/// The environment a child ends with: the snapshot with `remove` taken out, then `env` laid over.
fn effective(snapshot: &[(&str, &str)], sent: &Sent) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = snapshot
        .iter()
        .filter(|(name, _)| !sent.remove.iter().any(|removed| removed == name))
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    for (name, value) in &sent.env {
        vars.retain(|(held, _)| held != name);
        vars.push((name.clone(), value.clone()));
    }
    vars
}

fn traced(context: Option<(String, Option<String>)>) -> (Rig, Ran) {
    let mut rig = probe_rig();
    rig.env = ProcessEnv::from_vars([
        ("TRACEPARENT".into(), "00-caller-caller-01".into()),
        ("TRACESTATE".into(), "caller=1".into()),
    ]);
    rig.roots.context = context;
    let mut script = on_the_worktree();
    script.extend([press('o'), Step::Wait(OPENED), press('q')]);
    let ran = rig.run(script);
    ran.success();
    (rig, ran)
}

#[test]
fn the_action_runs_under_its_own_root_and_its_context_replaces_the_callers() {
    let (rig, _) = traced(Some((
        "00-action-action-01".into(),
        Some("action=1".into()),
    )));
    let roots = locked(&rig.roots.opened);
    let mine: Vec<_> = roots
        .iter()
        .filter(|root| root.name == roots::PLUGIN_ACTION)
        .collect();
    assert_eq!(mine.len(), 1, "one root for one action");
    assert!(mine[0].ended);
    assert_ne!(mine[0].opened_on, thread::current().id(), "on a worker");
    assert_eq!(mine[0].operations[0], "plugin action");
    assert!(
        locked(&rig.roots.outside)
            .iter()
            .all(|name| *name != "plugin action"),
        "the operation is under the root, not under the session"
    );
    let attributes = &mine[0].attributes;
    for (key, value) in [
        (PLUGIN_ATTRIBUTE, "probe"),
        (PLUGIN_ACTION_ATTRIBUTE, "open"),
        (PLUGIN_SCOPE_ATTRIBUTE, "worktree"),
        (PLUGIN_OUTCOME_ATTRIBUTE, "succeeded"),
    ] {
        assert!(
            attributes.iter().any(|(k, v)| *k == key && v == value),
            "{key}={value} in {attributes:?}"
        );
    }
    for (key, value) in attributes {
        for private in ["/ws", "SECRET", "secret", "open.sh", "/bin/sh", "{"] {
            assert!(!value.contains(private), "{key}={value}");
        }
    }
    drop(roots);
    let sent = sent(&rig);
    let env = effective(
        &[
            ("TRACEPARENT", "00-caller-caller-01"),
            ("TRACESTATE", "caller=1"),
        ],
        &sent[0],
    );
    assert!(env.contains(&("TRACEPARENT".into(), "00-action-action-01".into())));
    assert!(env.contains(&("TRACESTATE".into(), "action=1".into())));
}

#[test]
fn an_action_context_without_tracestate_removes_the_callers() {
    let (rig, _) = traced(Some(("00-action-action-01".into(), None)));
    let sent = sent(&rig);
    let env = effective(
        &[
            ("TRACEPARENT", "00-caller-caller-01"),
            ("TRACESTATE", "caller=1"),
        ],
        &sent[0],
    );
    assert!(env.contains(&("TRACEPARENT".into(), "00-action-action-01".into())));
    assert!(!env.iter().any(|(name, _)| name == "TRACESTATE"), "{env:?}");
}

#[test]
fn without_a_recorded_context_the_callers_variables_are_untouched() {
    let (rig, _) = traced(None);
    let sent = sent(&rig);
    assert!(
        sent[0].env.is_empty() && sent[0].remove.is_empty(),
        "{:?}",
        sent[0]
    );
}

#[test]
fn quitting_while_an_action_runs_cancels_it_and_joins_its_worker() {
    let mut rig = probe_rig();
    rig.hold_exchange = true;
    let mut script = on_the_worktree();
    script.extend([
        press('o'),
        Step::Do(Box::new(|| rig.gate.wait_reached())),
        press('q'),
    ]);
    let ran = rig.run(script);
    ran.success();
    assert_eq!(sent(&rig).len(), 1);
    assert_eq!(
        rig.roots.ended(),
        locked(&rig.roots.opened).len(),
        "every root ended"
    );
    assert!(
        ran.seen
            .screens
            .iter()
            .all(|screen| !screen.contains(OPENED))
    );
}
