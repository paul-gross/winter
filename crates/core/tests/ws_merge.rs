//! `ws merge`: worktrees and standalones of fixture repositories, run through the host's git, asserting the
//! events, the rows of both streams, each checkout's commits, and the calls of git.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use winter_workspace_core::{CommandError, MergeOptionError, Termination};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

use in_process::{Ended, InProcess};

const WORKTREES: [&str; 4] = ["alpha/api", "alpha/web", "beta/api", "beta/web"];

/// A workspace of the project `api`, whose main branch is `main`, and `web`, whose main branch is `trunk`,
/// each with a worktree in `alpha` and `beta`, and of the standalones asked for. Every source checkout holds,
/// on its main branch, one commit its worktrees lack.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

const PROJECTS: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\n\n\
    [[project_repository]]\nname = \"web\"\nmain_branch = \"trunk\"\n";

impl Fixture {
    fn new() -> Self {
        Self::configured("", &[])
    }

    /// `extra` follows the entry of `web` in the configuration; each of `standalones` is a name and the `ref`
    /// it declares, and is cloned from a remote of its own.
    fn configured(extra: &str, standalones: &[(&str, Option<&str>)]) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let mut config = format!("{PROJECTS}{extra}");
        for (name, declared) in standalones {
            config.push_str(&format!("\n[[standalone_repository]]\nname = \"{name}\"\n"));
            if let Some(declared) = declared {
                config.push_str(&format!("ref = \"{declared}\"\n"));
            }
        }
        let envs = ["alpha", "beta"];
        let mut builder = WorkspaceBuilder::new(&tree)
            .config(&config)
            .seeded_project("api", &envs)
            .seeded_project("web", &envs);
        for (name, _) in standalones {
            builder = builder.remote(name, vec![commit("seed", "README")]);
        }
        let root = builder.build().expect("a workspace").root;
        let fixture = Self { tree, root };
        for (name, _) in standalones {
            fixture
                .git_support()
                .clone_remote(name, &fixture.root.join(name))
                .expect("a clone");
        }
        fixture.git("projects/web", &["checkout", "--quiet", "-b", "trunk"]);
        fixture.commit_in("projects/api", "ahead.txt");
        fixture.commit_in("projects/web", "ahead.txt");
        fixture
    }

    fn git_support(&self) -> Git<'_> {
        Git::new(&self.tree).expect("git")
    }

    fn git(&self, repository: &str, args: &[&str]) -> String {
        self.git_support()
            .run(&self.root.join(repository), args)
            .expect("git output")
            .trim()
            .to_owned()
    }

    fn rev(&self, repository: &str, name: &str) -> String {
        self.git(repository, &["rev-parse", name])
    }

    fn head(&self, repository: &str) -> String {
        self.rev(repository, "HEAD")
    }

    fn heads(&self) -> Vec<String> {
        WORKTREES.iter().map(|at| self.head(at)).collect()
    }

    /// The number of parents of `HEAD` of `repository`.
    fn parents(&self, repository: &str) -> usize {
        self.git(repository, &["log", "-1", "--format=%P"])
            .split_whitespace()
            .count()
    }

    fn in_merge(&self, repository: &str) -> bool {
        let git_dir = self.git(repository, &["rev-parse", "--absolute-git-dir"]);
        Path::new(&git_dir).join("MERGE_HEAD").exists()
    }

    /// Commits the new file `file`, which holds the name of `repository`, on its checked-out branch.
    fn commit_in(&self, repository: &str, file: &str) {
        self.git_support()
            .commit(&self.root.join(repository), &commit(repository, file))
            .expect("a commit");
    }

    /// Makes the branch `name` in `repository`, one commit ahead of what is checked out, which stays so.
    fn branch_ahead(&self, repository: &str, name: &str) {
        self.git(repository, &["checkout", "--quiet", "-b", name]);
        self.commit_in(repository, "branch.txt");
        self.git(repository, &["checkout", "--quiet", "-"]);
    }

    fn record_git(&self) {
        stand_in_git::record(&self.tree, "");
    }

    /// The calls noted so far, each as the directory below the root and the arguments.
    fn calls(&self) -> Vec<(String, String)> {
        stand_in_git::calls(&self.tree, &self.root)
    }

    /// Whether any call was started in `directory`.
    fn called_in(&self, directory: &str) -> bool {
        self.calls().iter().any(|(cwd, _)| cwd == directory)
    }

    fn merge(&self, args: &[&str]) -> Ended {
        InProcess::new(&[&["ws", "merge"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
            .run()
    }

    /// The events of a `--json` run with `args`, and its ending.
    fn events(&self, args: &[&str]) -> (Vec<Value>, Ended) {
        let ended = self.merge(&[&["--json"], args].concat());
        let events = ended
            .stdout
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON line"))
            .collect();
        (events, ended)
    }
}

fn commit(message: &str, file: &str) -> CommitSpec {
    CommitSpec {
        message: message.to_owned(),
        files: vec![(file.to_owned(), format!("{message}\n").into_bytes())],
        ..CommitSpec::default()
    }
}

fn started(source_ref: &str) -> Value {
    json!({"type": "merge_started", "source_ref": source_ref})
}

fn completed(success: bool) -> Value {
    json!({"type": "merge_completed", "success": success})
}

fn merged(scope: &str, repo: &str, result: &str) -> Value {
    counted(scope, repo, result, 0, 0)
}

fn counted(scope: &str, repo: &str, result: &str, ahead: u64, behind: u64) -> Value {
    json!({
        "type": "repo_merged", "scope": scope, "repo": repo, "result": result,
        "ahead": ahead, "behind": behind,
    })
}

/// The `repo_merged` events of `events`, by scope and repository: they arrive in completion order.
fn by_target(events: &[Value]) -> Vec<Value> {
    let mut found: Vec<Value> = events
        .iter()
        .filter(|event| event["type"] == "repo_merged")
        .cloned()
        .collect();
    found.sort_by_key(|event| format!("{}/{}", event["scope"], event["repo"]));
    found
}

#[test]
fn each_worktree_takes_the_main_branch_of_its_own_project_and_nothing_is_fetched() {
    let fixture = Fixture::new();
    let api = fixture.rev("projects/api", "main");
    let web = fixture.rev("projects/web", "trunk");
    fixture.record_git();

    let (events, ended) = fixture.events(&["{main}", "*/*"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(ended.stderr, "");
    assert_eq!(events.len(), 6, "{events:?}");
    assert_eq!(events[0], started("{main}"));
    assert_eq!(events[5], completed(true));
    assert_eq!(
        by_target(&events),
        [
            merged("alpha", "api", "fast_forwarded"),
            merged("alpha", "web", "fast_forwarded"),
            merged("beta", "api", "fast_forwarded"),
            merged("beta", "web", "fast_forwarded"),
        ]
    );
    assert_eq!(fixture.heads(), [api.clone(), web.clone(), api, web]);
    assert!(
        fixture
            .calls()
            .iter()
            .all(|(_, args)| !args.starts_with("fetch")),
        "{:?}",
        fixture.calls()
    );

    let again = fixture.merge(&["{main}", "alpha/api"]);

    again.assert_succeeded("ws merge");
    assert_eq!(
        again.stdout,
        "→ merging {main}\n[alpha/api] up-to-date\n\n✓ merge complete\n"
    );
}

#[test]
fn a_token_that_is_no_alias_refuses_the_run_before_any_event_and_any_git() {
    let fixture = Fixture::new();
    fixture.record_git();

    let ended = fixture.merge(&["--json", "{mian}", "*/*"]);

    assert!(
        matches!(
            &ended.termination,
            Termination::Command(error) if matches!(**error, CommandError::RefToken(_))
        ),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(ended.stdout, "");
    assert_eq!(fixture.calls(), Vec::new());
}

#[test]
fn a_ref_one_repository_lacks_is_skipped_there_and_merged_elsewhere() {
    let fixture = Fixture::new();
    fixture.branch_ahead("projects/api", "side");
    let side = fixture.rev("projects/api", "side");
    let web = fixture.head("alpha/web");

    let ended = fixture.merge(&["side", "alpha"]);

    ended.assert_reported("ws merge");
    assert!(
        ended.stdout.starts_with("→ merging side\n"),
        "{}",
        ended.stdout
    );
    assert!(
        ended.stdout.contains("[alpha/api] fast-forwarded\n"),
        "{}",
        ended.stdout
    );
    assert_eq!(
        ended.stderr,
        "[alpha/web] skipped: source ref not found\n\n✗ merge had errors\n"
    );
    assert_eq!(fixture.head("alpha/api"), side);
    assert_eq!(fixture.head("alpha/web"), web);
}

#[test]
fn a_diverged_worktree_is_left_unless_a_merge_is_asked_for() {
    let fixture = Fixture::new();
    fixture.commit_in("beta/api", "local.txt");
    let head = fixture.head("beta/api");

    let (events, ended) = fixture.events(&["{main}", "beta/api"]);

    ended.assert_reported("ws merge");
    assert_eq!(
        by_target(&events),
        [counted("beta", "api", "diverged", 1, 1)]
    );
    assert_eq!(events.last(), Some(&completed(false)));
    assert_eq!(fixture.head("beta/api"), head);
    assert!(!fixture.in_merge("beta/api"));

    let (events, ended) = fixture.events(&["{main}", "beta/api", "--merge"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(by_target(&events), [merged("beta", "api", "merged")]);
    assert_eq!(fixture.parents("beta/api"), 2);
}

#[test]
fn no_ff_makes_a_merge_commit_where_a_fast_forward_would_do() {
    let fixture = Fixture::new();

    let ended = fixture.merge(&["{main}", "alpha/api", "--no-ff"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        ended.stdout,
        "→ merging {main}\n[alpha/api] merged (merge commit created)\n\n✓ merge complete\n"
    );
    assert_eq!(fixture.parents("alpha/api"), 2);
}

#[test]
fn a_merge_that_conflicts_is_aborted_and_reported_as_diverged() {
    let fixture = Fixture::new();
    // The same new file with other content on each side.
    fixture.commit_in("alpha/api", "ahead.txt");
    let head = fixture.head("alpha/api");

    let (events, ended) = fixture.events(&["{main}", "alpha/api", "--merge"]);

    ended.assert_reported("ws merge");
    assert_eq!(
        by_target(&events),
        [counted("alpha", "api", "diverged", 1, 1)]
    );
    assert!(!fixture.in_merge("alpha/api"));
    assert_eq!(fixture.head("alpha/api"), head);
    assert_eq!(fixture.git("alpha/api", &["status", "--porcelain"]), "");
}

#[test]
fn local_changes_block_a_merge_unless_they_are_saved_around_it() {
    let fixture = Fixture::new();
    fixture.branch_ahead("projects/api", "side");
    fixture.git("projects/api", &["checkout", "--quiet", "side"]);
    fs::write(fixture.root.join("projects/api/README"), "theirs\n").expect("a file");
    fixture.git("projects/api", &["commit", "--quiet", "-am", "readme"]);
    fixture.git("projects/api", &["checkout", "--quiet", "main"]);
    let side = fixture.rev("projects/api", "side");
    let readme = fixture.root.join("alpha/api/README");
    fs::write(fixture.root.join("alpha/api/README"), "x\nmine\n").expect("a change");

    let (events, ended) = fixture.events(&["side", "alpha/api"]);

    ended.assert_reported("ws merge");
    assert_eq!(
        by_target(&events),
        [merged("alpha", "api", "dirty_blocked")]
    );
    assert_ne!(fixture.head("alpha/api"), side);
    assert_eq!(fs::read_to_string(&readme).expect("the file"), "x\nmine\n");

    // A change that does not meet those of the ref is carried through.
    fixture.git("alpha/api", &["checkout", "--quiet", "--", "README"]);
    fs::write(fixture.root.join("alpha/api/note"), "mine\n").expect("a file");
    fixture.git("alpha/api", &["add", "note"]);

    let (events, ended) = fixture.events(&["side", "alpha/api", "--autostash"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        by_target(&events),
        [merged("alpha", "api", "fast_forwarded")]
    );
    assert_eq!(fixture.head("alpha/api"), side);
    assert_eq!(
        fs::read_to_string(fixture.root.join("alpha/api/note")).expect("the file"),
        "mine\n"
    );
}

#[test]
fn only_pinned_merges_into_the_pinned_worktrees_alone() {
    let fixture = Fixture::configured("pinned = true\n", &[]);
    let api = fixture.head("alpha/api");
    let trunk = fixture.rev("projects/web", "trunk");
    fixture.record_git();

    let (events, ended) = fixture.events(&["{main}", "alpha", "--only-pinned"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        by_target(&events),
        [merged("alpha", "web", "fast_forwarded")]
    );
    assert_eq!(fixture.head("alpha/web"), trunk);
    assert_eq!(fixture.head("alpha/api"), api);
    assert!(!fixture.called_in("alpha/api"), "{:?}", fixture.calls());
}

#[test]
fn exclude_pinned_reports_each_pinned_worktree_it_leaves_out_and_starts_no_git_in_it() {
    let fixture = Fixture::configured("pinned = true\n", &[]);
    let web = [fixture.head("alpha/web"), fixture.head("beta/web")];
    fixture.record_git();

    let (events, ended) = fixture.events(&["{main}", "*/*", "--exclude-pinned"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        by_target(&events),
        [
            merged("alpha", "api", "fast_forwarded"),
            merged("alpha", "web", "skipped_pinned"),
            merged("beta", "api", "fast_forwarded"),
            merged("beta", "web", "skipped_pinned"),
        ]
    );
    assert_eq!(events.last(), Some(&completed(true)));
    assert_eq!([fixture.head("alpha/web"), fixture.head("beta/web")], web);
    assert!(
        !fixture.called_in("alpha/web") && !fixture.called_in("beta/web"),
        "{:?}",
        fixture.calls()
    );

    let text = fixture.merge(&["{main}", "alpha/web", "--exclude-pinned"]);

    text.assert_succeeded("ws merge");
    assert_eq!(
        text.stdout,
        "→ merging {main}\n[alpha/web] skipped (pinned)\n\n✓ merge complete\n"
    );
}

#[test]
fn an_absent_standalone_is_warned_named_in_an_event_and_given_no_git() {
    let fixture = Fixture::configured("", &[("lib", None)]);
    fs::remove_dir_all(fixture.root.join("lib")).expect("a removal");
    fixture.record_git();

    let (events, ended) = fixture.events(&["{main}", "--standalone"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        events,
        [json!({
            "type": "target_missing", "env": "standalone", "repo": "lib", "reason": "absent",
        })]
    );
    assert_eq!(
        ended.stderr,
        "warning: standalone/lib — missing on disk (run `winter ws init`)\n"
    );
    assert_eq!(fixture.calls(), Vec::new());

    let text = fixture.merge(&["{main}", "--standalone"]);

    text.assert_succeeded("ws merge");
    assert_eq!(text.stdout, "Nothing to merge\n");
}

#[test]
fn no_matched_worktree_is_nothing_to_merge() {
    let fixture = Fixture::new();
    fixture.record_git();

    let text = fixture.merge(&["{main}", "nomatch*/*"]);
    let json = fixture.merge(&["--json", "{main}", "alpha", "--only-pinned"]);

    text.assert_succeeded("ws merge");
    assert_eq!(
        (text.stdout.as_str(), text.stderr.as_str()),
        ("Nothing to merge\n", "")
    );
    json.assert_succeeded("ws merge");
    assert_eq!((json.stdout.as_str(), json.stderr.as_str()), ("", ""));
    assert_eq!(fixture.calls(), Vec::new());
}

#[test]
fn all_reaches_the_matched_worktrees_and_the_standalones_in_one_run() {
    let fixture = Fixture::configured("", &[("lib", None)]);
    fixture.branch_ahead("lib", "side");
    fixture.branch_ahead("projects/api", "side");

    let (events, ended) = fixture.events(&["side", "alpha/api", "--all"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        by_target(&events),
        [
            merged("alpha", "api", "fast_forwarded"),
            merged("standalone", "lib", "fast_forwarded"),
        ]
    );
    assert_eq!(fixture.head("lib"), fixture.rev("lib", "side"));
}

#[test]
fn a_standalone_held_at_a_tag_stays_and_one_pinned_to_a_branch_is_merged() {
    let fixture = Fixture::configured("", &[("lib", Some("v1")), ("tool", Some("main"))]);
    for name in ["lib", "tool"] {
        fixture.git(name, &["tag", "v1"]);
        fixture.branch_ahead(name, "side");
    }
    let lock = fixture.root.join(".winter/config.lock");
    let locked = format!(
        "[[standalone_repository]]\nname = \"tool\"\nref = \"main\"\ncommit = \"{}\"\n",
        fixture.head("tool")
    );
    fs::write(&lock, &locked).expect("a lock");
    let held = fixture.head("lib");
    fixture.record_git();

    let ended = fixture.merge(&["side", "--standalone"]);

    ended.assert_succeeded("ws merge");
    assert!(
        ended.stdout.contains("[standalone/lib] held @ v1\n"),
        "{}",
        ended.stdout
    );
    assert!(
        ended.stdout.contains("[standalone/tool] fast-forwarded\n"),
        "{}",
        ended.stdout
    );
    assert_eq!(fixture.head("lib"), held);
    assert_eq!(fixture.head("tool"), fixture.rev("tool", "side"));
    assert_eq!(fs::read_to_string(&lock).expect("the lock"), locked);
    assert!(
        fixture
            .calls()
            .iter()
            .filter(|(cwd, _)| cwd == "lib")
            .all(|(_, args)| args.starts_with("rev-parse")),
        "{:?}",
        fixture.calls()
    );
}

#[test]
fn a_declared_ref_that_does_not_resolve_fails_its_standalone_alone() {
    let fixture = Fixture::configured("", &[("lib", Some("nowhere")), ("tool", None)]);
    for name in ["lib", "tool"] {
        fixture.branch_ahead(name, "side");
    }
    let head = fixture.head("lib");

    let (events, ended) = fixture.events(&["side", "--standalone"]);

    ended.assert_reported("ws merge");
    assert_eq!(
        by_target(&events),
        [
            merged("standalone", "lib", "error"),
            merged("standalone", "tool", "fast_forwarded"),
        ]
    );
    assert_eq!(events.last(), Some(&completed(false)));
    assert_eq!(fixture.head("lib"), head);
    assert!(
        ended.stderr.starts_with("[standalone/lib] error: "),
        "{}",
        ended.stderr
    );

    let text = fixture.merge(&["side", "--standalone"]);

    text.assert_reported("ws merge");
    assert!(
        text.stderr.starts_with("[standalone/lib] error: "),
        "{}",
        text.stderr
    );
}

#[test]
fn a_checkout_git_does_not_accept_fails_and_nothing_is_merged_into_the_repository_around_it() {
    let fixture = Fixture::configured("", &[("lib", None)]);
    stand_in_git::enclose(&fixture.tree, &fixture.root);
    fixture.branch_ahead(".", "side");
    let enclosing = fixture.head(".");
    // It still looks like a repository to the selection, and git does not take it for one.
    fs::write(fixture.root.join("lib/.git/HEAD"), "").expect("a file");

    let ended = fixture.merge(&["side", "--standalone"]);

    ended.assert_reported("ws merge");
    assert!(
        ended
            .stderr
            .starts_with("[standalone/lib] error: checkout at "),
        "{}",
        ended.stderr
    );
    assert_eq!(fixture.head("."), enclosing);
}

#[test]
fn a_git_that_cannot_be_started_ends_the_run_with_no_result_and_no_completion() {
    let fixture = Fixture::new();
    let nowhere = fixture.tree.root().join("nowhere");

    let ended = InProcess::new(&["ws", "merge", "--json", "{main}", "alpha"])
        .cwd(&fixture.root)
        .pinned(&fixture.tree.env())
        .env("PATH", &nowhere.to_string_lossy())
        .run();

    assert!(
        matches!(ended.termination, Termination::Internal(_)),
        "{:?}",
        ended.termination
    );
    let events: Vec<Value> = ended
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect();
    assert_eq!(events, [started("{main}")]);
}

#[test]
fn a_refused_combination_writes_nothing_and_starts_no_git() {
    let fixture = Fixture::new();
    fixture.record_git();

    let ended = fixture.merge(&["{main}", "--all"]);

    let termination = ended.wrote_nothing(1, "no pattern");
    assert!(
        matches!(
            &termination,
            Termination::Command(error) if matches!(
                **error,
                CommandError::MergeOptions(MergeOptionError::PatternRequired)
            )
        ),
        "{termination:?}"
    );
    assert_eq!(fixture.calls(), Vec::new());
}

#[test]
fn a_standalone_takes_its_own_main_branch() {
    let fixture = Fixture::configured("", &[("lib", None)]);
    let config = fixture.root.join(".winter/config.toml");
    let declared = fs::read_to_string(&config).expect("a config");
    // The entry of the standalone is the last one of the file.
    fs::write(&config, format!("{declared}main_branch = \"stable\"\n")).expect("a config");
    fixture.branch_ahead("lib", "stable");

    let (events, ended) = fixture.events(&["{main}", "--standalone"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        by_target(&events),
        [merged("standalone", "lib", "fast_forwarded")]
    );
    assert_eq!(fixture.head("lib"), fixture.rev("lib", "stable"));
}

#[test]
fn a_standalone_held_at_a_commit_stays() {
    let fixture = Fixture::configured("", &[("lib", None)]);
    let held = fixture.head("lib");
    let config = fixture.root.join(".winter/config.toml");
    let declared = fs::read_to_string(&config).expect("a config");
    fs::write(&config, format!("{declared}ref = \"{held}\"\n")).expect("a config");
    fixture.branch_ahead("lib", "side");

    let (events, ended) = fixture.events(&["side", "--standalone"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        by_target(&events),
        [merged("standalone", "lib", "held_pin")]
    );
    assert_eq!(fixture.head("lib"), held);
}

#[test]
fn all_keeps_every_standalone_whatever_the_pinned_option() {
    for (option, worktrees) in [
        (
            "--only-pinned",
            vec![merged("alpha", "web", "fast_forwarded")],
        ),
        (
            "--exclude-pinned",
            vec![
                merged("alpha", "api", "fast_forwarded"),
                merged("alpha", "web", "skipped_pinned"),
            ],
        ),
    ] {
        let fixture = Fixture::configured("pinned = true\n", &[("lib", None)]);
        fixture.branch_ahead("lib", "side");
        fixture.branch_ahead("projects/api", "side");
        fixture.branch_ahead("projects/web", "side");

        let (events, ended) = fixture.events(&["side", "alpha", "--all", option]);

        ended.assert_succeeded(option);
        let mut expected = worktrees;
        expected.push(merged("standalone", "lib", "fast_forwarded"));
        assert_eq!(by_target(&events), expected, "{option}");
    }
}

#[test]
fn a_missing_worktree_is_named_before_the_run_starts_and_the_others_are_merged() {
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.root.join("alpha/api")).expect("a removal");

    let (events, ended) = fixture.events(&["{main}", "alpha"]);

    ended.assert_succeeded("ws merge");
    assert_eq!(
        events,
        [
            json!({"type": "target_missing", "env": "alpha", "repo": "api", "reason": "absent"}),
            started("{main}"),
            merged("alpha", "web", "fast_forwarded"),
            completed(true),
        ]
    );
}
