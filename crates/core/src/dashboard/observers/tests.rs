use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::*;
use crate::config_load;
use crate::config_model::Workspace as Loaded;
use crate::dashboard::collect::{EnvState, Environment, Following, Read};
use crate::dashboard::plugins::resolve_plugins;
use crate::files::MemoryFiles;
use crate::process::Homes;
use crate::programs::{Exchanged, Exit, Outcome as Exchange};
use crate::status::{HeadIdentity, Probed, WorktreeRow};

const CONFIG: &str = "main_branch = \"main\"\n\
    [[project_repository]]\nname = \"api\"\n\
    [[project_repository]]\nname = \"web\"\n";

fn loaded() -> Loaded {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", CONFIG.as_bytes());
    config_load::load(&files, Path::new("/ws")).expect("a workspace")
}

/// A registry of personal plugins, each an id with its observers as (id, scopes).
fn registry(plugins: &[(&str, &[(&str, &str)])]) -> PluginRegistry {
    let mut files = MemoryFiles::default().with("/ws/.winter/config.toml", CONFIG.as_bytes());
    for (plugin, observers) in plugins {
        let mut text = format!("version = 1\nid = \"{plugin}\"\n");
        for (id, scopes) in *observers {
            text.push_str(&format!(
                "[[observations]]\nid = \"{id}\"\nscopes = [{scopes}]\ncommand = [\"./observe\"]\n"
            ));
        }
        files = files.with(
            &format!("/home/me/.config/winter/plugins/{plugin}/winter-plugin.toml"),
            text.as_bytes(),
        );
    }
    let homes = Homes {
        own: Some(PathBuf::from("/home/me")),
        user: |_| None,
    };
    resolve_plugins(&files, &homes, &loaded())
}

const WORKTREE: &str = "\"worktree\"";
const HEADER: &str = "\"environment\"";

fn observers(plugins: &[(&str, &[(&str, &str)])]) -> Observers {
    Observers::new(1, &registry(plugins))
}

fn probed(head: &str, dirty: u64) -> Read<Probed> {
    on_branch("topic", head, dirty)
}

fn on_branch(branch: &str, head: &str, dirty: u64) -> Read<Probed> {
    Read::Ok(Probed {
        unborn: false,
        identity: HeadIdentity {
            branch: Some(branch.as_bytes().to_vec()),
            upstream: None,
            head: Some(head.as_bytes().to_vec()),
        },
        row: WorktreeRow {
            repo: "r".to_owned(),
            branch: None,
            upstream: None,
            ahead: 0,
            behind: 0,
            tracking_ahead: 0,
            tracking_behind: 0,
            tracking_ref_present: false,
            staged: 0,
            unstaged: 0,
            untracked: 0,
            dirty,
            last_commit_subject: None,
            pinned: false,
            main_branch: "main".to_owned(),
            nested: None,
        },
    })
}

fn alpha(api: Read<Probed>, web: Read<Probed>) -> Vec<Environment> {
    vec![Environment {
        name: "alpha".to_owned(),
        state: EnvState::Read {
            cells: vec![api, web],
            following: Following {
                branch: None,
                others: 0,
            },
        },
    }]
}

fn accept(observers: &mut Observers, environments: &[Environment], observe: bool) -> Vec<Chunk> {
    let workspace = loaded();
    observers.accept(
        &Snapshot {
            workspace: &workspace,
            environments,
        },
        observe,
    )
}

/// The result of `chunk` when its program ends as `outcome` and replies `item` of each ref it was sent.
fn answered(chunk: &Chunk, outcome: Exchange, item: impl Fn(&str) -> Value) -> Observed {
    let request: Value = serde_json::from_slice(&chunk.batch.request).expect("a request");
    let items: Vec<Value> = request["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|sent| {
            let mut reply = item(sent["ref"].as_str().expect("a ref"));
            reply["ref"] = sent["ref"].clone();
            reply
        })
        .collect();
    let exchanged = Exchanged {
        outcome,
        reply: json!({ "items": items }).to_string().into_bytes(),
        stdout_bytes: 0,
        stderr_bytes: 0,
    };
    Observed {
        key: chunk.key,
        generation: chunk.generation,
        subjects: chunk.batch.subjects(),
        result: chunk.batch.decode(&exchanged).map_err(ChunkError::Batch),
    }
}

fn spanned(text: &str) -> Value {
    json!({"spans": [{"text": text, "tone": "accent"}], "target": {"private": text}})
}

fn publish(observers: &mut Observers, chunk: &Chunk, text: &str) {
    let observed = answered(chunk, Exchange::Success, |_| spanned(text));
    assert!(observers.complete(observed).is_some(), "the run is current");
}

/// The state of each observer at a place, with the text of its spans.
fn at(observers: &Observers, repository: Option<&str>) -> Vec<String> {
    observers
        .marks("alpha", repository)
        .map(|(owner, state)| {
            let spans = |spans: &[Span]| spans.iter().map(|span| span.text.clone()).collect();
            let shown = |all: &[Span]| -> String {
                let texts: Vec<String> = spans(all);
                texts.concat()
            };
            let state = match state {
                State::Waiting { prior: None } => "waiting".to_owned(),
                State::Waiting { prior: Some(prior) } => format!("waiting {}", shown(prior)),
                State::Spans { spans, target } => {
                    let held = if target.is_some() { " +target" } else { "" };
                    format!("spans {}{held}", shown(spans))
                }
                State::Empty => "empty".to_owned(),
                State::Failed(_) => "failed".to_owned(),
                State::Unavailable => "unavailable".to_owned(),
            };
            format!("{owner}: {state}")
        })
        .collect()
}

#[test]
fn an_absent_worktree_has_no_entry_and_only_a_changed_identity_loses_its_prior_spans() {
    let mut observers = observers(&[("p", &[("mr", WORKTREE)])]);
    let first = accept(&mut observers, &alpha(probed("a1", 0), Read::Absent), true);
    assert_eq!(at(&observers, Some("web")), [""; 0]);
    assert_eq!(at(&observers, None), [""; 0], "no header is observed");
    assert_eq!(at(&observers, Some("api")), ["p: waiting"]);
    publish(&mut observers, &first[0], "!1");
    assert_eq!(at(&observers, Some("api")), ["p: spans !1 +target"]);

    let second = accept(&mut observers, &alpha(probed("a1", 3), Read::Absent), true);
    assert_eq!(at(&observers, Some("api")), ["p: waiting !1"]);
    publish(&mut observers, &second[0], "!2");

    accept(&mut observers, &alpha(probed("a2", 0), Read::Absent), true);
    assert_eq!(at(&observers, Some("api")), ["p: waiting"]);

    accept(&mut observers, &alpha(Read::Absent, Read::Absent), true);
    assert_eq!(at(&observers, Some("api")), [""; 0]);
}

#[test]
fn a_headers_identity_includes_its_members() {
    let mut observers = observers(&[("p", &[("env", HEADER)])]);
    let first = accept(
        &mut observers,
        &alpha(probed("a1", 0), probed("b1", 0)),
        true,
    );
    publish(&mut observers, &first[0], "ok");

    accept(
        &mut observers,
        &alpha(probed("a1", 0), probed("b1", 0)),
        true,
    );
    assert_eq!(at(&observers, None), ["p: waiting ok"]);

    accept(
        &mut observers,
        &alpha(probed("a1", 0), probed("b2", 0)),
        true,
    );
    assert_eq!(at(&observers, None), ["p: waiting"]);
    assert_eq!(at(&observers, Some("api")), [""; 0]);
}

#[test]
fn a_revoke_leaves_every_entry_waiting_with_no_target() {
    let mut observers = observers(&[("p", &[("mr", WORKTREE)])]);
    let first = accept(
        &mut observers,
        &alpha(probed("a1", 0), probed("b1", 0)),
        true,
    );
    publish(&mut observers, &first[0], "!1");

    assert_eq!(observers.revoke().len(), 1);
    observers.revoke();

    assert_eq!(at(&observers, Some("api")), ["p: waiting !1"]);
    assert_eq!(at(&observers, Some("web")), ["p: waiting !1"]);
}

#[test]
fn an_accept_that_does_not_observe_queues_nothing_and_leaves_entries_waiting() {
    let mut observers = observers(&[("p", &[("mr", WORKTREE)])]);

    let chunks = accept(&mut observers, &alpha(probed("a1", 0), Read::Absent), false);

    assert!(chunks.is_empty());
    assert_eq!(at(&observers, Some("api")), ["p: waiting"]);
}

#[test]
fn a_late_completion_of_an_ended_run_changes_nothing_of_any_owner() {
    let mut observers = observers(&[("p", &[("mr", WORKTREE)]), ("q", &[("ci", WORKTREE)])]);
    let snapshot = alpha(probed("a1", 0), Read::Absent);
    let old = accept(&mut observers, &snapshot, true);
    let new = accept(&mut observers, &snapshot, true);
    publish(&mut observers, &new[1], "new q");

    for outcome in [Exchange::Success, Exchange::Exit(Exit::Code(1))] {
        let late = answered(&old[0], outcome, |_| spanned("old p"));
        assert!(observers.complete(late).is_none());
    }

    assert_eq!(
        at(&observers, Some("api")),
        ["p: waiting", "q: spans new q +target"]
    );
}

#[test]
fn a_failure_marks_only_its_own_observer_batch_and_is_recorded_without_values() {
    let mut observers = observers(&[("p", &[("mr", WORKTREE)]), ("q", &[("ci", WORKTREE)])]);
    let chunks = accept(
        &mut observers,
        &alpha(probed("a1", 0), probed("b1", 0)),
        true,
    );
    publish(&mut observers, &chunks[1], "q");

    let applied = observers
        .complete(answered(&chunks[0], Exchange::Deadline, |_| spanned("p")))
        .expect("current");

    assert_eq!(
        at(&observers, Some("api")),
        ["p: failed", "q: spans q +target"]
    );
    assert_eq!(
        at(&observers, Some("web")),
        ["p: failed", "q: spans q +target"]
    );
    let failure = applied.failure.expect("a whole batch failed");
    assert_eq!(failure.location, "Plugin p: observer mr");
    assert!(matches!(
        &failure.cause,
        Cause::Other(reason) if reason == "its program did not end in time"
    ));
}

#[test]
fn an_item_reply_is_a_mark_alone() {
    let mut observers = observers(&[("p", &[("mr", WORKTREE)])]);
    let chunks = accept(
        &mut observers,
        &alpha(probed("a1", 0), probed("b1", 0)),
        true,
    );

    let applied = observers
        .complete(answered(&chunks[0], Exchange::Success, |id| match id {
            "r0" => json!({"empty": true}),
            _ => json!({"error": "down"}),
        }))
        .expect("current");

    assert!(applied.failure.is_none());
    assert_eq!(at(&observers, Some("api")), ["p: empty"]);
    assert_eq!(at(&observers, Some("web")), ["p: failed"]);
}

#[test]
fn observers_are_ordered_by_owner_then_observer_id() {
    let mut observers = observers(&[
        ("zed", &[("a", WORKTREE)]),
        ("abc", &[("z", WORKTREE), ("b", WORKTREE)]),
    ]);
    let chunks = accept(&mut observers, &alpha(probed("a1", 0), Read::Absent), true);

    let order: Vec<_> = chunks
        .iter()
        .map(|chunk| (chunk.batch.owner.as_str(), chunk.batch.observer.as_str()))
        .collect();
    assert_eq!(order, [("abc", "b"), ("abc", "z"), ("zed", "a")]);
}

#[test]
fn an_inventory_that_could_not_be_listed_marks_every_worktree_and_the_header_unavailable() {
    let mut observers = observers(&[("p", &[("mr", "\"worktree\", \"environment\"")])]);
    let environments = vec![Environment {
        name: "alpha".to_owned(),
        state: EnvState::Unreadable,
    }];

    let chunks = accept(&mut observers, &environments, true);

    assert!(chunks.is_empty());
    for repository in [None, Some("api"), Some("web")] {
        assert_eq!(at(&observers, repository), ["p: unavailable"]);
    }
}

#[test]
fn a_subject_too_large_to_send_fails_alone() {
    let mut observers = observers(&[("p", &[("mr", WORKTREE)])]);
    let huge = on_branch(&"x".repeat(1 << 20), "a1", 0);

    let chunks = accept(&mut observers, &alpha(huge, probed("b1", 0)), true);

    assert_eq!(at(&observers, Some("api")), ["p: failed"]);
    assert_eq!(at(&observers, Some("web")), ["p: waiting"]);
    assert_eq!(chunks.len(), 1);
}
