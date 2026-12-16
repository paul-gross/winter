use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::*;
use crate::config_load;
use crate::dashboard::collect::{EnvState, Following};
use crate::files::MemoryFiles;
use crate::programs::Exit;
use crate::status::{HeadIdentity, Probed, WorktreeRow};

const CONFIG: &str = "main_branch = \"main\"\n\
    [[project_repository]]\nname = \"api\"\nmain_branch = \"develop\"\n\
    [[project_repository]]\nname = \"web\"\n";

const BOTH: [Scope; 2] = [Scope::Worktree, Scope::Environment];

fn loaded() -> Loaded {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", CONFIG.as_bytes());
    config_load::load(&files, Path::new("/ws")).expect("a workspace")
}

fn probed(repo: &str, head: &str) -> Read<Probed> {
    Read::Ok(Probed {
        unborn: false,
        identity: HeadIdentity {
            branch: Some(b"topic".to_vec()),
            upstream: None,
            head: Some(head.as_bytes().to_vec()),
        },
        row: WorktreeRow {
            repo: repo.to_owned(),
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
            dirty: 0,
            last_commit_subject: None,
            pinned: false,
            main_branch: "main".to_owned(),
            nested: None,
        },
    })
}

fn read(name: &str, cells: Vec<Read<Probed>>) -> EnvironmentRead {
    EnvironmentRead {
        name: name.to_owned(),
        state: EnvState::Read {
            cells,
            following: Following {
                branch: None,
                others: 0,
            },
        },
    }
}

fn taken(environments: &[EnvironmentRead], scopes: &[Scope]) -> Subjects {
    let workspace = loaded();
    subjects(
        &Snapshot {
            workspace: &workspace,
            environments,
        },
        scopes,
    )
}

/// The header or `env/repo` each subject names.
fn names(subjects: &[Subject]) -> Vec<String> {
    subjects
        .iter()
        .map(|subject| match subject {
            Subject::Environment(environment) => environment.name.clone(),
            Subject::Worktree {
                environment,
                repository,
                ..
            } => format!("{environment}/{}", repository.repository.name),
        })
        .collect()
}

fn info() -> WorkspaceInfo {
    WorkspaceInfo {
        root: "/ws".into(),
        main_branch: "main".into(),
    }
}

fn request(batch: &Batch) -> Value {
    serde_json::from_slice(&batch.request).expect("a request")
}

#[test]
fn each_environment_sends_its_header_then_its_present_worktrees_in_configuration_order() {
    let environments = [
        read("alpha", vec![probed("api", "a1"), probed("web", "b2")]),
        read("beta", vec![Read::Absent, probed("web", "c3")]),
    ];
    let subjects = taken(&environments, &BOTH);
    assert_eq!(
        names(&subjects.present),
        ["alpha", "alpha/api", "alpha/web", "beta", "beta/web"]
    );
    assert!(subjects.unavailable.is_empty());

    let plan = plan("gitlab", "mr", &info(), subjects.present);
    let [batch] = plan.batches.as_slice() else {
        panic!("one batch");
    };
    assert_eq!(
        (batch.owner.as_str(), batch.observer.as_str()),
        ("gitlab", "mr")
    );
    let web = json!({"name": "web", "path": "/ws/beta/web", "main_branch": "main",
        "branch": "topic", "upstream": null, "head": "c3"});
    let sent = request(batch);
    assert_eq!(sent["version"], 1);
    assert_eq!(sent["kind"], "observe");
    assert_eq!(sent["id"], "mr");
    assert_eq!(
        sent["workspace"],
        json!({"root": "/ws", "main_branch": "main"})
    );
    assert_eq!(
        sent["items"][3],
        json!({"ref": "r3", "selection": {"scope": "environment",
            "environment": {"name": "beta", "path": "/ws/beta", "worktrees": [web.clone()]}}})
    );
    assert_eq!(
        sent["items"][4],
        json!({"ref": "r4", "selection": {"scope": "worktree",
            "environment": {"name": "beta", "path": "/ws/beta"}, "repository": web}})
    );
}

#[test]
fn only_the_declared_scopes_are_taken() {
    let environments = [read("alpha", vec![probed("api", "a1"), Read::Absent])];
    assert_eq!(
        names(&taken(&environments, &[Scope::Environment]).present),
        ["alpha"]
    );
    assert_eq!(
        names(&taken(&environments, &[Scope::Worktree]).present),
        ["alpha/api"]
    );
}

#[test]
fn a_failed_probe_sends_no_partial_environment_and_keeps_the_readable_worktrees() {
    let unlisted = EnvironmentRead {
        name: "gamma".to_owned(),
        state: EnvState::Unreadable,
    };
    let mut lossy = probed("api", "a1");
    if let Read::Ok(probed) = &mut lossy {
        probed.identity.branch = Some(OsStr::from_bytes(b"\xff").as_bytes().to_vec());
    }
    let environments = [
        read("alpha", vec![Read::Unreadable, probed("web", "b2")]),
        read("beta", vec![lossy, probed("web", "c3")]),
        unlisted,
    ];
    let subjects = taken(&environments, &BOTH);
    assert_eq!(names(&subjects.present), ["alpha/web", "beta/web"]);
    let refused: Vec<_> = subjects
        .unavailable
        .iter()
        .map(|item| {
            (
                item.scope,
                item.environment.as_str(),
                item.repository.as_deref(),
                item.refusal.clone(),
            )
        })
        .collect();
    let incomplete = |environment: &str| Refusal::IncompleteInventory {
        environment: environment.to_owned(),
    };
    let not_utf8 = Refusal::Unavailable {
        what: "a branch that is not UTF-8".to_owned(),
    };
    let unreadable = Refusal::Unreadable {
        target: "alpha/api".to_owned(),
    };
    assert_eq!(
        refused,
        [
            (Scope::Environment, "alpha", None, incomplete("alpha")),
            (Scope::Worktree, "alpha", Some("api"), unreadable),
            (Scope::Environment, "beta", None, not_utf8.clone()),
            (Scope::Worktree, "beta", Some("api"), not_utf8),
            (Scope::Environment, "gamma", None, incomplete("gamma")),
            (Scope::Worktree, "gamma", None, incomplete("gamma")),
        ]
    );
}

fn subject(name: &str, padding: usize) -> Subject {
    Subject::Environment(EnvironmentInfo {
        name: name.to_owned(),
        path: format!("/ws/{}", "p".repeat(padding)),
        worktrees: Vec::new(),
    })
}

/// The subjects of each batch, after checking that its request asks about exactly what its ref map holds.
fn sent(plan: &Plan) -> Vec<Vec<String>> {
    plan.batches
        .iter()
        .map(|batch| {
            let asked: Vec<Value> = batch
                .refs
                .iter()
                .map(|(id, subject)| json!({"ref": id, "selection": subject.to_json()}))
                .collect();
            assert_eq!(request(batch)["items"], Value::Array(asked));
            let subjects: Vec<Subject> = batch
                .refs
                .iter()
                .map(|(_, subject)| subject.clone())
                .collect();
            names(&subjects)
        })
        .collect()
}

#[test]
fn a_request_fills_the_limit_exactly_and_splits_one_byte_past_it() {
    let subjects = || vec![subject("a", 10), subject("b", 10), subject("c", 10)];
    let two = split("o", "mr", &info(), subjects()[..2].to_vec(), usize::MAX);
    let limit = two.batches[0].request.len();

    let fits = split("o", "mr", &info(), subjects(), limit);
    assert_eq!(sent(&fits), [vec!["a", "b"], vec!["c"]]);
    assert_eq!(fits.batches[0].request.len(), limit);

    let short = split("o", "mr", &info(), subjects(), limit - 1);
    assert_eq!(sent(&short), [["a"], ["b"], ["c"]]);
    assert!(
        short
            .batches
            .iter()
            .all(|batch| batch.request.len() < limit)
    );
}

#[test]
fn a_subject_alone_is_sent_at_the_limit_and_oversized_one_byte_past_it() {
    let subjects = || vec![subject("a", 10)];
    let whole = split("o", "mr", &info(), subjects(), usize::MAX);
    let limit = whole.batches[0].request.len();

    let fits = split("o", "mr", &info(), subjects(), limit);
    assert_eq!(sent(&fits), [["a"]]);
    assert!(fits.oversized.is_empty());

    let over = split("o", "mr", &info(), subjects(), limit - 1);
    assert!(over.batches.is_empty());
    assert_eq!(names(&over.oversized), ["a"]);
}

#[test]
fn an_oversized_subject_fails_alone_and_the_rest_are_sent_within_the_shared_limit() {
    let subjects = vec![
        subject("a", 600 * 1024),
        subject("huge", BACKGROUND.request),
        subject("b", 600 * 1024),
        subject("c", 1),
    ];
    let plan = plan("o", "mr", &info(), subjects);
    assert_eq!(names(&plan.oversized), ["huge"]);
    assert_eq!(sent(&plan), [vec!["a"], vec!["b", "c"]]);
    for batch in &plan.batches {
        assert!(batch.request.len() <= BACKGROUND.request);
    }
}

fn batch() -> Batch {
    let subjects = vec![subject("a", 1), subject("b", 1), subject("c", 1)];
    plan("gitlab", "mr", &info(), subjects).batches.remove(0)
}

fn replied(outcome: Outcome, reply: &str) -> Exchanged {
    Exchanged {
        outcome,
        reply: reply.as_bytes().to_vec(),
        stdout_bytes: reply.len() as u64,
        stderr_bytes: 0,
    }
}

fn outcomes(items: Value) -> Vec<ItemOutcome> {
    let reply = json!({"items": items}).to_string();
    batch()
        .decode(&replied(Outcome::Success, &reply))
        .expect("a reply")
        .into_iter()
        .map(|(_, outcome)| outcome)
        .collect()
}

fn shown(text: &str) -> ItemOutcome {
    ItemOutcome::Spans {
        spans: vec![Span {
            text: text.to_owned(),
            tone: Tone::Normal,
        }],
        target: None,
    }
}

#[test]
fn the_dashboard_topic_gitlab_reply_decodes_each_subject_and_its_private_target() {
    let environments = [read(
        "alpha",
        vec![probed("api", "a1"), probed("web", "b2")],
    )];
    let subjects = taken(&environments, &BOTH).present;
    let batch = plan("gitlab", "mr", &info(), subjects).batches.remove(0);
    let reply = crate::topics::dashboard_gitlab_example("json");
    let decoded = batch.decode(&replied(Outcome::Success, reply)).unwrap();
    assert_eq!(
        names(
            &decoded
                .iter()
                .map(|(subject, _)| subject.clone())
                .collect::<Vec<_>>()
        ),
        ["alpha", "alpha/api", "alpha/web"]
    );
    let expected = [
        (vec![("2 merge requests", Tone::Normal)], None),
        (
            vec![("!482", Tone::Accent), (" ✔", Tone::Success)],
            Some("https://gitlab.example/team/api/-/merge_requests/482"),
        ),
        (
            vec![("!517", Tone::Accent), (" ✗", Tone::Error)],
            Some("https://gitlab.example/team/web/-/merge_requests/517"),
        ),
    ];
    for ((_, outcome), (expected_spans, expected_url)) in decoded.iter().zip(expected) {
        let ItemOutcome::Spans { spans, target } = outcome else {
            panic!("expected spans, got {outcome:?}");
        };
        assert_eq!(
            spans
                .iter()
                .map(|span| (span.text.as_str(), span.tone))
                .collect::<Vec<_>>(),
            expected_spans
        );
        assert_eq!(
            target
                .as_ref()
                .map(|target| target.object()["url"].as_str().unwrap()),
            expected_url
        );
    }
}

fn span_of(text: &str) -> Value {
    json!([{"text": text, "tone": "normal"}])
}

#[test]
fn shuffled_results_reach_their_own_subjects_and_unknown_refs_and_fields_change_nothing() {
    let reply = json!({"source": "other", "items": [
        {"ref": "r2", "error": "timed\nout\u{1b}"},
        {"ref": "zz", "spans": span_of("stray")},
        {"spans": span_of("no ref")},
        {"ref": 1, "empty": true},
        "noise",
        {"ref": "r1", "empty": true, "native": "clean"},
        {"ref": "r0", "spans": span_of("!482"), "owner": "other", "observer": "x",
            "subject": "b", "target": {"url": "secret"}},
    ]});
    let batch = batch();
    let decoded = batch
        .decode(&replied(Outcome::Success, &reply.to_string()))
        .expect("a reply");
    let subjects: Vec<Subject> = decoded.iter().map(|(subject, _)| subject.clone()).collect();
    assert_eq!(names(&subjects), ["a", "b", "c"]);
    let ItemOutcome::Spans { spans, target } = &decoded[0].1 else {
        panic!("spans");
    };
    assert_eq!(spans[0].text, "!482");
    let target = target.as_ref().expect("a target");
    assert_eq!(target.object()["url"], "secret");
    assert!(!format!("{decoded:?}").contains("secret"));
    assert_eq!(decoded[1].1, ItemOutcome::Empty);
    assert_eq!(decoded[2].1, ItemOutcome::Reported("timed\\nout^[".into()));
}

#[test]
fn a_missing_or_duplicate_ref_fails_that_item_alone() {
    let decoded = outcomes(json!([
        {"ref": "r0", "spans": span_of("one")},
        {"ref": "r2", "spans": span_of("kept")},
        {"ref": "r0", "empty": true},
        {"ref": "r0", "spans": span_of("three")},
    ]));
    assert_eq!(
        decoded,
        [ItemOutcome::Duplicate, ItemOutcome::Missing, shown("kept")]
    );
}

#[test]
fn a_malformed_result_fails_that_item_alone() {
    let ok = span_of("x");
    for bad in [
        json!({}),
        json!({"spans": []}),
        json!({"spans": span_of(""), "target": {}}),
        json!({"spans": span_of(" \t\n\u{200b}\u{1b}")}),
        json!({"spans": "x"}),
        json!({"spans": [{"text": "x", "tone": "red"}]}),
        json!({"spans": [{"text": "x"}]}),
        json!({"spans": [{"text": 1, "tone": "normal"}]}),
        json!({"spans": [{"text": "x", "tone": "normal"}, {"text": "y", "tone": "?"}]}),
        json!({"spans": ok.clone(), "target": "url"}),
        json!({"spans": ok.clone(), "target": null}),
        json!({"spans": ok.clone(), "empty": true}),
        json!({"spans": ok.clone(), "error": "no"}),
        json!({"empty": false}),
        json!({"error": 1}),
    ] {
        let mut result = bad.clone();
        result["ref"] = json!("r1");
        let decoded = outcomes(json!([result, {"ref": "r0", "spans": ok.clone()}]));
        assert_eq!(
            decoded,
            [shown("x"), ItemOutcome::Malformed, ItemOutcome::Missing],
            "{bad}"
        );
    }
}

#[test]
fn controls_and_newlines_in_span_text_are_escaped() {
    let decoded = outcomes(json!([{"ref": "r0", "spans": span_of("!1\nok\u{1b}[2J")}]));
    assert_eq!(decoded[0], shown("!1\\nok^[[2J"));
}

#[test]
fn every_tone_is_read_and_a_blank_span_beside_a_visible_one_is_kept() {
    let tones = ["normal", "muted", "accent", "success", "warning", "error"];
    let spans: Vec<Value> = tones
        .iter()
        .map(|tone| json!({"text": " ", "tone": tone}))
        .chain([json!({"text": "✔", "tone": "success"})])
        .collect();
    let decoded = outcomes(json!([{"ref": "r0", "spans": spans}]));
    let ItemOutcome::Spans { spans, .. } = &decoded[0] else {
        panic!("spans");
    };
    let read: Vec<Tone> = spans.iter().map(|span| span.tone).collect();
    assert_eq!(
        read,
        [
            Tone::Normal,
            Tone::Muted,
            Tone::Accent,
            Tone::Success,
            Tone::Warning,
            Tone::Error,
            Tone::Success,
        ]
    );
}

#[test]
fn a_bad_envelope_or_a_failed_program_is_a_batch_error_with_no_item_outcome() {
    for reply in [
        "",
        "not json",
        "[]",
        "{}",
        "{\"items\":{}}",
        "{\"items\":[]} {\"items\":[]}",
    ] {
        assert_eq!(
            batch().decode(&replied(Outcome::Success, reply)),
            Err(BatchError::InvalidReply),
            "{reply}"
        );
    }
    for outcome in [Outcome::Deadline, Outcome::Exit(Exit::Code(1))] {
        assert_eq!(
            batch().decode(&replied(outcome, "{\"items\":[]}")),
            Err(BatchError::Failed(outcome))
        );
    }
}
