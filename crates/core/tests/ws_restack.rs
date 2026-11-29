//! The restack command's documents, refusals, and recovery over isolated real-git stacks.

use std::fs;
use std::io::{self, Write};

use serde_json::{Value, json};
use winter_workspace_core::{ChainError, CommandError, Termination};
use winter_workspace_test_support::{CommitSpec, StackedEnvs, TempTree, snapshot};

#[path = "support/in_process.rs"]
mod in_process;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

use in_process::{Ended, InProcess};

fn fixture() -> StackedEnvs {
    let f = StackedEnvs::at_main("[[project_repository]]\nname = \"api\"\n", &["api"]);
    f.stack("api");
    f
}

fn restack(f: &StackedEnvs, args: &[&str]) -> Ended {
    InProcess::new(&[&["ws", "restack"], args].concat())
        .cwd(&f.root)
        .pinned(&f.tree.env())
        .run()
}

#[test]
fn invalid_chains_end_before_any_git_or_output() {
    let f = fixture();
    stand_in_git::record(&f.tree, "");
    for (args, expected) in [
        (
            vec!["a*", "main"],
            ChainError::GlobElement {
                element: "a*".into(),
            },
        ),
        (
            vec!["a?", "main"],
            ChainError::GlobElement {
                element: "a?".into(),
            },
        ),
        (
            vec!["a[", "main"],
            ChainError::GlobElement {
                element: "a[".into(),
            },
        ),
        (
            vec!["a/b", "main"],
            ChainError::ScopedElement {
                element: "a/b".into(),
            },
        ),
        (vec!["", "main"], ChainError::EmptyElement),
        (vec!["upper", ""], ChainError::EmptyBase),
        (vec!["main"], ChainError::OneToken),
    ] {
        let termination = restack(&f, &args).wrote_nothing(1, "invalid chain");
        assert!(
            matches!(&termination, Termination::Command(error)
                if matches!(error.as_ref(), CommandError::Chain(found)
                    if found.to_string() == expected.to_string())),
            "{args:?}: {termination:?}"
        );
    }
    assert!(stand_in_git::calls(&f.tree, &f.root).is_empty());
}

#[test]
fn no_tokens_is_a_usage_error_without_git() {
    let f = fixture();
    stand_in_git::record(&f.tree, "");
    let ended = restack(&f, &[]);
    assert_eq!(ended.termination.exit_code(), 2);
    assert_eq!(ended.stdout, "");
    assert!(stand_in_git::calls(&f.tree, &f.root).is_empty());
}

#[test]
fn bad_ref_tokens_and_missing_workspace_return_errors_without_git() {
    let f = fixture();
    stand_in_git::record(&f.tree, "");
    let termination =
        restack(&f, &["upper", "lower", "{mian}", "--json"]).wrote_nothing(1, "bad token");
    assert!(matches!(&termination, Termination::Command(error)
        if matches!(error.as_ref(), CommandError::RefToken(_))));
    assert!(stand_in_git::calls(&f.tree, &f.root).is_empty());

    let tree = TempTree::new().expect("an isolated tree");
    stand_in_git::record(&tree, "");
    let termination = InProcess::new(&["ws", "restack", "upper", "main"])
        .cwd(tree.root())
        .pinned(&tree.env())
        .run()
        .wrote_nothing(1, "no workspace");
    assert!(
        matches!(termination, Termination::Config(_)),
        "{termination:?}"
    );
    assert!(stand_in_git::calls(&tree, tree.root()).is_empty());
}

#[test]
fn dry_run_freezes_bottom_first_boundaries_and_changes_nothing() {
    let f = fixture();
    let main = f.sha("lower", "api", "main");
    let lower = f.sha("lower", "api", "lower");
    f.commit_main("api", "new-main");
    stand_in_git::record(&f.tree, "");
    let before = snapshot(&f.root);

    let document =
        restack(&f, &["upper", "lower", "main", "--dry-run", "--json"]).document("dry run");

    assert_eq!(
        document,
        json!({"links": [
            {"env": "lower", "predecessor": "main", "repos": [
                {"repo_name": "api", "boundary": main, "source": "fork-point"}
            ]},
            {"env": "upper", "predecessor": "lower", "repos": [
                {"repo_name": "api", "boundary": lower, "source": "fork-point"}
            ]}
        ]})
    );
    assert_eq!(snapshot(&f.root), before);
    assert!(
        stand_in_git::calls(&f.tree, &f.root)
            .iter()
            .all(|(_, args)| !args.starts_with("rebase"))
    );
}

#[test]
fn dirty_chain_is_refused_without_changes_and_text_explains_recovery() {
    let f = fixture();
    fs::write(f.worktree("upper", "api").join("upper.txt"), "dirty\n").expect("a change");
    let before = snapshot(&f.root);

    let ended = restack(&f, &["upper", "lower", "main", "--json"]);
    ended.assert_reported("dirty stack");
    assert_eq!(ended.stderr, "");
    let document: Value = serde_json::from_str(&ended.stdout).expect("one document");
    assert_eq!(
        document,
        json!({"refusals": [{
            "result": "refused-dirty", "env": "upper", "predecessor": "lower",
            "repos": ["api"], "element": null
        }]})
    );
    assert_eq!(snapshot(&f.root), before);

    let text = restack(&f, &["upper", "lower", "main"]);
    text.assert_reported("dirty text");
    for phrase in ["dirty", "upper onto lower", "api", "commit or stash"] {
        assert!(text.stdout.contains(phrase), "{}", text.stdout);
    }
    assert_eq!(snapshot(&f.root), before);
}

#[test]
fn successful_replay_reports_every_link_and_preserves_tracking() {
    let f = fixture();
    f.commit_main("api", "new-main");
    for env in ["lower", "upper"] {
        f.out(env, "api", &["branch", "--set-upstream-to=origin/main"]);
    }
    let tracking = ["lower", "upper"].map(|env| {
        f.out(
            env,
            "api",
            &["rev-parse", "--symbolic-full-name", "@{upstream}"],
        )
    });
    stand_in_git::record(&f.tree, "");

    let document = restack(&f, &["upper", "lower", "main", "--json"]).document("replay");

    assert_eq!(document["conflict"], Value::Null);
    assert_eq!(document["failure"], Value::Null);
    assert_eq!(document["remaining"], json!({"links": [], "refusals": []}));
    assert_eq!(
        document["completed"],
        json!([
            {"env": "lower", "repo_name": "api", "result": "rebased"},
            {"env": "upper", "repo_name": "api", "result": "rebased"}
        ])
    );
    for (index, env) in ["lower", "upper"].iter().enumerate() {
        assert_eq!(document["links"][index]["env"], *env);
        assert_eq!(document["links"][index]["repos"][0]["outcome"], "rebased");
        assert_eq!(
            f.out(
                env,
                "api",
                &["rev-parse", "--symbolic-full-name", "@{upstream}"]
            ),
            tracking[index]
        );
    }
    assert_eq!(
        f.out("upper", "api", &["log", "--format=%s", "lower..upper"]),
        "upper.txt"
    );
    assert!(
        stand_in_git::calls(&f.tree, &f.root)
            .iter()
            .all(|(_, args)| !args.starts_with("push") && !args.starts_with("fetch"))
    );

    let again = restack(&f, &["upper", "lower", "main", "--json"]).document("already replayed");
    for link in again["links"].as_array().expect("links") {
        assert_eq!(link["repos"][0]["outcome"], "up-to-date");
    }
}

#[test]
fn conflict_reports_unreached_links_and_the_same_command_resumes_after_continue() {
    let f = fixture();
    f.git()
        .commit(
            &f.clone_of("api"),
            &CommitSpec {
                message: "conflicting main".into(),
                files: vec![("lower.txt".into(), b"main version\n".to_vec())],
                ..CommitSpec::default()
            },
        )
        .expect("a conflicting commit");
    let replayed = f.sha("lower", "api", "lower");
    let upper = f.sha("upper", "api", "upper");
    let args = ["upper", "lower", "main", "--json"];

    let ended = restack(&f, &args);
    ended.assert_reported("conflict");
    assert_eq!(ended.stderr, "");
    let document: Value = serde_json::from_str(&ended.stdout).expect("one document");
    assert_eq!(
        document["conflict"],
        json!({
            "env": "lower", "predecessor": "main", "repo_name": "api",
            "replayed_commit": replayed, "conflicted_paths": ["lower.txt"]
        })
    );
    assert_eq!(document["failure"], Value::Null);
    assert_eq!(document["links"][0]["repos"][0]["outcome"], "conflict");
    assert_eq!(document["links"][1]["repos"][0]["outcome"], Value::Null);
    assert_eq!(f.sha("upper", "api", "upper"), upper);
    assert!(
        !document["remaining"]["links"]
            .as_array()
            .expect("remaining")
            .is_empty()
    );

    fs::write(f.worktree("lower", "api").join("lower.txt"), "resolved\n").expect("resolution");
    f.out("lower", "api", &["add", "lower.txt"]);
    f.out(
        "lower",
        "api",
        &["-c", "core.editor=true", "rebase", "--continue"],
    );

    let resumed = restack(&f, &args).document("resume");
    assert_eq!(resumed["conflict"], Value::Null);
    assert_eq!(resumed["failure"], Value::Null);
    assert_eq!(resumed["remaining"], json!({"links": [], "refusals": []}));
    assert_eq!(
        f.out("upper", "api", &["log", "--format=%s", "lower..upper"]),
        "upper.txt"
    );
}

#[test]
fn help_and_context_expose_chain_options_and_recovery() {
    let f = fixture();
    let help = restack(&f, &["--help"]);
    help.assert_success("help");
    for phrase in ["ENV", "BASE", "--cut", "--dry-run", "--json"] {
        assert!(help.stdout.contains(phrase), "{}", help.stdout);
    }
    let topic = InProcess::new(&["context", "ws/restack"])
        .cwd(&f.root)
        .pinned(&f.tree.env())
        .run();
    topic.assert_success("restack topic");
    for phrase in [
        "top",
        "BASE",
        "bottom",
        "pinned",
        "--cut",
        "--dry-run",
        "conflict",
    ] {
        assert!(topic.stdout.contains(phrase), "{}", topic.stdout);
    }
}

#[test]
fn cut_applies_only_to_bottom_and_pinned_and_nonparticipating_repos_are_distinct() {
    let f = StackedEnvs::at_main(
        "[[project_repository]]\nname = \"api\"\n\n\
         [[project_repository]]\nname = \"web\"\n\n\
         [[project_repository]]\nname = \"held\"\npinned = true\n",
        &["api", "web", "held"],
    );
    for repo in ["api", "web", "held"] {
        f.stack(repo);
    }
    f.out("upper", "web", &["checkout", "--detach"]);
    f.out("lower", "web", &["branch", "-D", "upper"]);
    let cut = "origin/main";
    let document = restack(
        &f,
        &[
            "upper",
            "lower",
            "main",
            "--cut",
            cut,
            "--dry-run",
            "--json",
        ],
    )
    .document("cut and participation");
    assert_eq!(
        document["links"][0]["repos"]
            .as_array()
            .expect("repos")
            .len(),
        2
    );
    assert_eq!(document["links"][0]["repos"][0]["source"], "cut");
    assert_eq!(document["links"][0]["repos"][1]["source"], "cut");
    assert_eq!(document["links"][1]["repos"][0]["source"], "fork-point");
    assert_eq!(
        document["links"][1]["repos"][1],
        json!({
            "repo_name": "web", "boundary": null, "source": null
        })
    );
    let run =
        restack(&f, &["upper", "lower", "main", "--cut", cut, "--json"]).document("skipped run");
    assert_eq!(run["links"][1]["repos"][1]["outcome"], "skipped");
}

#[test]
fn ordinary_rebase_failure_reports_null_outcome_and_can_be_retried() {
    let f = fixture();
    f.commit_main("api", "new-main");
    stand_in_git::record(
        &f.tree,
        "if [ \"$1\" = rebase ]; then printf 'fixture write failure\\n' >&2; exit 1; fi",
    );
    let before = f.sha("upper", "api", "upper");
    let ended = restack(&f, &["upper", "lower", "main", "--json"]);
    ended.assert_reported("write failure");
    assert_eq!(ended.stderr, "");
    let document: Value = serde_json::from_str(&ended.stdout).expect("one document");
    assert_eq!(document["conflict"], Value::Null);
    assert_eq!(document["failure"]["env"], "lower");
    assert_eq!(document["failure"]["repo_name"], "api");
    assert!(
        document["failure"]["message"]
            .as_str()
            .expect("message")
            .contains("fixture write failure")
    );
    assert_eq!(document["completed"], json!([]));
    for link in document["links"].as_array().expect("links") {
        assert_eq!(link["repos"][0]["outcome"], Value::Null);
    }
    assert_eq!(
        document["remaining"]["links"]
            .as_array()
            .expect("remaining")
            .len(),
        2
    );
    assert_eq!(f.sha("upper", "api", "upper"), before);
    stand_in_git::record(&f.tree, "");
    restack(&f, &["upper", "lower", "main", "--json"]).document("retry");
}

struct Closed;

impl Write for Closed {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::BrokenPipe.into())
    }
}

#[test]
fn failed_result_write_takes_precedence_over_success_and_reported() {
    for mode in ["preview", "run", "refusal", "failure"] {
        let f = fixture();
        if mode == "refusal" {
            fs::write(f.worktree("upper", "api").join("upper.txt"), "dirty").expect("change");
        }
        if mode == "failure" {
            f.commit_main("api", "new-main");
            stand_in_git::record(&f.tree, "if [ \"$1\" = rebase ]; then exit 1; fi");
        }
        let mut args = vec!["ws", "restack", "upper", "lower", "main", "--json"];
        if mode == "preview" {
            args.push("--dry-run");
        }
        let ended = InProcess::new(&args)
            .cwd(&f.root)
            .pinned(&f.tree.env())
            .run_with_stdout(&mut Closed);
        assert!(
            matches!(ended.termination, Termination::BrokenPipe),
            "{mode}: {:?}",
            ended.termination
        );
        assert_eq!(ended.stderr, "");
    }
}
