//! `ws fetch`: source checkouts and standalones cloned from fixture remotes, run through the host's git,
//! asserting the events, the rows of both streams, and each checkout's refs.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use winter_workspace_core::{CommandError, EnvNameError, ScopeError, SelectionError, Termination};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

/// A workspace of the projects `api` and `web`, each with a worktree in `alpha` and `beta`, and of the
/// standalone `lib`, every one cloned from a remote of its own on `main`.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n\n\
    [[standalone_repository]]\nname = \"lib\"\n";

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let envs = ["alpha", "beta"];
        let root = WorkspaceBuilder::new(&tree)
            .config(CONFIG)
            .seeded_project("api", &envs)
            .seeded_project("web", &envs)
            .remote("lib", vec![commit("seed", "README")])
            .build()
            .expect("a workspace")
            .root;
        let fixture = Self { tree, root };
        fixture
            .git_support()
            .clone_remote("lib", &fixture.root.join("lib"))
            .expect("a clone");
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

    fn head(&self, repository: &str) -> String {
        self.git(repository, &["rev-parse", "HEAD"])
    }

    fn origin_main(&self, repository: &str) -> String {
        self.git(repository, &["rev-parse", "origin/main"])
    }

    /// Adds a commit to the remote `name`, made elsewhere.
    fn push(&self, name: &str) -> String {
        self.git_support()
            .push_to_remote(name, &commit("more", "more.txt"))
            .expect("a commit")
    }

    /// Makes a commit on the checked-out branch of `repository`.
    fn commit_locally(&self, repository: &str) {
        self.git_support()
            .commit(&self.root.join(repository), &commit("local", "local.txt"))
            .expect("a commit");
    }

    /// Points `origin` of `repository` at a path that holds no repository.
    fn lose_remote(&self, repository: &str) {
        let gone = self.tree.root().join("remotes").join("gone.git");
        self.git(
            repository,
            &["remote", "set-url", "origin", &gone.to_string_lossy()],
        );
    }

    /// Puts `script` before the host's git on the pinned `PATH`; `$PATH` in it no longer holds the stand-in.
    fn stand_in_git(&self, script: &str) {
        let stub = self.tree.root().join("bin/git");
        let text = format!("#!/bin/sh\nPATH=${{PATH#*:}}\nexport PATH\n{script}\n");
        fs::write(&stub, text).expect("a stand-in git");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("an executable");
    }

    /// A stand-in git that notes the working directory and the arguments of each call, then runs the host's.
    fn record_git(&self) {
        let calls = self.calls_file();
        self.stand_in_git(&format!(
            "printf '%s|%s\\n' \"$(pwd)\" \"$*\" >>'{}'\nexec git \"$@\"",
            calls.display()
        ));
    }

    fn calls_file(&self) -> PathBuf {
        self.tree.root().join("git-calls")
    }

    /// The calls noted so far, each as the directory below the root and the arguments.
    fn calls(&self) -> Vec<(String, String)> {
        let root = fs::canonicalize(&self.root).expect("the root");
        fs::read_to_string(self.calls_file())
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (cwd, args) = line.split_once('|').expect("a call");
                let cwd = PathBuf::from(cwd);
                let below = cwd.strip_prefix(&root).unwrap_or(&cwd);
                (below.display().to_string(), args.to_owned())
            })
            .collect()
    }

    /// The directories `git fetch` was started in, sorted.
    fn fetched_in(&self) -> Vec<String> {
        let mut directories: Vec<String> = self
            .calls()
            .into_iter()
            .filter(|(_, args)| args == "fetch origin")
            .map(|(cwd, _)| cwd)
            .collect();
        directories.sort();
        directories
    }

    fn invocation(&self, args: &[&str]) -> InProcess {
        InProcess::new(&[&["ws", "fetch"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
    }

    fn fetch(&self, args: &[&str]) -> Ended {
        self.invocation(args).run()
    }

    /// The events of a `--json` run with `args`, and its ending.
    fn events(&self, args: &[&str]) -> (Vec<Value>, Ended) {
        let ended = self.fetch(&[&["--json"], args].concat());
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

fn started() -> Value {
    json!({"type": "fetch_started"})
}

fn completed(success: bool) -> Value {
    json!({"type": "fetch_completed", "success": success})
}

fn fetched(scope: &str, repo: &str, commits: u64) -> Value {
    json!({
        "type": "repo_fetched", "scope": scope, "repo": repo, "success": true,
        "commits": commits, "error": null, "warning": null,
    })
}

/// The `repo_fetched` events of `events`, by scope and repository: they arrive in completion order.
fn by_repository(events: &[Value]) -> Vec<Value> {
    let mut found: Vec<Value> = events
        .iter()
        .filter(|event| event["type"] == "repo_fetched")
        .cloned()
        .collect();
    found.sort_by_key(|event| format!("{}/{}", event["scope"], event["repo"]));
    found
}

#[track_caller]
fn succeeded(ended: &Ended) {
    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}: {}",
        ended.termination,
        ended.stderr
    );
}

#[track_caller]
fn reported(ended: &Ended) {
    assert!(
        matches!(ended.termination, Termination::Reported),
        "{:?}: {}",
        ended.termination,
        ended.stderr
    );
    assert_eq!(ended.termination.exit_code(), 1);
}

#[test]
fn each_project_is_fetched_once_in_its_source_checkout_and_no_worktree_moves() {
    let fixture = Fixture::new();
    let pushed = fixture.push("api");
    let worktrees = ["alpha/api", "beta/api", "alpha/web", "beta/web"];
    let heads: Vec<String> = worktrees.iter().map(|at| fixture.head(at)).collect();
    fixture.record_git();

    let (events, ended) = fixture.events(&[]);

    succeeded(&ended);
    assert_eq!(ended.stderr, "");
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(events[0], started());
    assert_eq!(events[3], completed(true));
    assert_eq!(
        by_repository(&events),
        [fetched("project", "api", 1), fetched("project", "web", 0)]
    );
    assert_eq!(fixture.fetched_in(), ["projects/api", "projects/web"]);
    assert_eq!(fixture.head("projects/api"), pushed);
    let after: Vec<String> = worktrees.iter().map(|at| fixture.head(at)).collect();
    assert_eq!(after, heads);
}

#[test]
fn text_rows_name_each_repository_and_the_ending() {
    let fixture = Fixture::new();
    fixture.push("api");

    let ended = fixture.fetch(&["alpha/api"]);

    succeeded(&ended);
    assert_eq!(
        ended.stdout,
        "→ fetching\n[project/api] ok (+1)\n\n✓ fetch complete\n"
    );
    assert_eq!(ended.stderr, "");
    assert_eq!(
        ended.announced,
        Some(vec!["ws".to_owned(), "fetch".to_owned()])
    );
}

#[test]
fn only_the_projects_of_the_matched_worktrees_are_fetched() {
    let fixture = Fixture::new();
    fixture.record_git();

    let (events, ended) = fixture.events(&["*/web"]);

    succeeded(&ended);
    assert_eq!(by_repository(&events), [fetched("project", "web", 0)]);
    assert_eq!(fixture.fetched_in(), ["projects/web"]);
}

#[test]
fn a_source_checkout_off_its_main_branch_is_fetched_warned_and_left_where_it_is() {
    let fixture = Fixture::new();
    fixture.git("projects/web", &["checkout", "--quiet", "-b", "side"]);
    fixture.git("projects/api", &["checkout", "--quiet", "--detach"]);
    let heads = [fixture.head("projects/api"), fixture.head("projects/web")];
    let pushed = [fixture.push("api"), fixture.push("web")];

    let (events, ended) = fixture.events(&[]);

    succeeded(&ended);
    let warned = |repo: &str, on: &str| {
        json!({
            "type": "repo_fetched", "scope": "project", "repo": repo, "success": true,
            "commits": 0, "error": null,
            "warning": format!(
                "source checkout is on {on}, not main_branch 'main'; fetched origin but did not \
                 fast-forward"
            ),
        })
    };
    assert_eq!(
        by_repository(&events),
        [
            warned("api", "a detached HEAD"),
            warned("web", "branch 'side'")
        ]
    );
    assert_eq!(
        [fixture.head("projects/api"), fixture.head("projects/web")],
        heads
    );
    assert_eq!(
        [
            fixture.origin_main("projects/api"),
            fixture.origin_main("projects/web")
        ],
        pushed
    );
}

#[test]
fn a_main_branch_that_cannot_fast_forward_fails_its_project_alone() {
    let fixture = Fixture::new();
    fixture.commit_locally("projects/api");
    let local = fixture.head("projects/api");
    let pushed = [fixture.push("api"), fixture.push("web")];

    let (events, ended) = fixture.events(&[]);

    reported(&ended);
    assert_eq!(events.last(), Some(&completed(false)));
    let repositories = by_repository(&events);
    assert_eq!(repositories[0]["success"], json!(false));
    assert_eq!(repositories[0]["commits"], json!(0));
    assert_eq!(repositories[0]["warning"], Value::Null);
    let error = repositories[0]["error"].as_str().expect("an error");
    assert!(
        error.starts_with(
            "source checkout sync failed for api\n  $ git merge --ff-only origin/main\n"
        ),
        "{error}"
    );
    assert_eq!(repositories[1], fetched("project", "web", 1));
    assert_eq!(fixture.head("projects/api"), local);
    // The fetch itself went through.
    assert_eq!(fixture.origin_main("projects/api"), pushed[0]);
    assert_eq!(fixture.head("projects/web"), pushed[1]);

    let text = fixture.fetch(&[]);

    reported(&text);
    assert_eq!(text.stdout, "→ fetching\n[project/web] up to date\n");
    assert!(
        text.stderr
            .starts_with("[project/api] error: source checkout sync failed for api\n"),
        "{}",
        text.stderr
    );
    assert!(
        text.stderr.ends_with("\n\n✗ fetch had errors\n"),
        "{}",
        text.stderr
    );
}

#[test]
fn an_unreachable_remote_fails_its_project_while_another_succeeds() {
    let fixture = Fixture::new();
    fixture.lose_remote("projects/api");
    fixture.push("web");

    let (events, ended) = fixture.events(&[]);

    reported(&ended);
    let repositories = by_repository(&events);
    let error = repositories[0]["error"].as_str().expect("an error");
    assert!(
        error.starts_with("fetch failed for api\n  $ git fetch origin\n"),
        "{error}"
    );
    assert_eq!(repositories[1], fetched("project", "web", 1));
    assert_eq!(events.last(), Some(&completed(false)));
}

#[test]
fn a_missing_source_checkout_fails_its_project_while_another_succeeds() {
    let fixture = Fixture::new();
    fs::rename(
        fixture.root.join("projects/api"),
        fixture.root.join("projects/moved"),
    )
    .expect("a rename");

    let (events, ended) = fixture.events(&[]);

    reported(&ended);
    let repositories = by_repository(&events);
    let error = repositories[0]["error"].as_str().expect("an error");
    assert!(error.starts_with("source checkout missing at "), "{error}");
    assert_eq!(repositories[1], fetched("project", "web", 0));
}

/// Makes the workspace root a repository on `main` that is one commit behind its `origin`, which is what a git
/// that searched upward from a broken checkout would fetch into and fast-forward. Answers its `HEAD` and its
/// `origin/main`.
fn enclose(fixture: &Fixture) -> [String; 2] {
    let git = fixture.git_support();
    let scratch = fixture.tree.root().join("enclosing");
    git.init(&scratch, "main").expect("a repository");
    fs::rename(scratch.join(".git"), fixture.root.join(".git")).expect("a rename");
    git.commit(&fixture.root, &commit("root", "root.txt"))
        .expect("a commit");
    let remote = git
        .bare_remote("root", "main", &[])
        .expect("a remote")
        .display()
        .to_string();
    fixture.git(".", &["remote", "add", "origin", &remote]);
    fixture.git(
        ".",
        &["push", "--quiet", "--set-upstream", "origin", "main"],
    );
    fixture.push("root");
    [fixture.head("."), fixture.origin_main(".")]
}

/// A way a checkout stops being a repository git accepts.
const DAMAGES: [&str; 6] = [
    "an empty directory",
    "a regular file",
    "an empty git directory",
    "an empty HEAD",
    "a HEAD of other text",
    "a gitfile that leads nowhere",
];

fn damage(checkout: &Path, how: &str) {
    let dot_git = checkout.join(".git");
    let write = |path: &Path, text: &str| fs::write(path, text).expect("a file");
    let remove = |path: &Path| fs::remove_dir_all(path).expect("a removal");
    let make = |path: &Path| fs::create_dir(path).expect("a directory");
    match how {
        "an empty directory" => {
            remove(checkout);
            make(checkout);
        }
        "a regular file" => {
            remove(checkout);
            write(checkout, "not a checkout\n");
        }
        "an empty git directory" => {
            remove(&dot_git);
            make(&dot_git);
        }
        "an empty HEAD" => write(&dot_git.join("HEAD"), ""),
        "a HEAD of other text" => write(&dot_git.join("HEAD"), "junk\n"),
        "a gitfile that leads nowhere" => {
            remove(&dot_git);
            write(&dot_git, "gitdir: /nowhere\n");
        }
        other => panic!("{other}"),
    }
}

#[test]
fn a_source_checkout_git_does_not_accept_fails_its_project_and_leaves_the_enclosing_repository() {
    for how in DAMAGES {
        let fixture = Fixture::new();
        let enclosing = enclose(&fixture);
        let source = fixture.root.join("projects/api");
        damage(&source, how);
        fixture.record_git();

        let (events, ended) = fixture.events(&[]);

        reported(&ended);
        let repositories = by_repository(&events);
        let error = repositories[0]["error"].as_str().expect("an error");
        let expected = format!("checkout at {} is not a git repository", source.display());
        assert!(error.starts_with(&expected), "{how}: {error}");
        assert_eq!(repositories[1], fetched("project", "web", 0), "{how}");
        assert_eq!(events.last(), Some(&completed(false)), "{how}");
        assert_eq!(fixture.fetched_in(), ["projects/web"], "{how}");
        assert_eq!(
            [fixture.head("."), fixture.origin_main(".")],
            enclosing,
            "{how}"
        );
    }
}

#[test]
fn a_standalone_git_does_not_accept_fails_and_fetches_nothing_into_the_enclosing_repository() {
    let fixture = Fixture::new();
    let enclosing = enclose(&fixture);
    damage(&fixture.root.join("lib"), "an empty HEAD");
    fixture.record_git();

    let (events, ended) = fixture.events(&["--standalone"]);

    reported(&ended);
    let error = by_repository(&events)[0]["error"]
        .as_str()
        .expect("an error")
        .to_owned();
    assert!(error.starts_with("checkout at "), "{error}");
    assert_eq!(fixture.fetched_in(), Vec::<String>::new());
    assert_eq!([fixture.head("."), fixture.origin_main(".")], enclosing);
}

#[test]
fn a_source_checkout_behind_a_symbolic_link_is_refreshed() {
    let fixture = Fixture::new();
    let pushed = fixture.push("api");
    let source = fixture.root.join("projects/api");
    let moved = fixture.tree.root().join("moved-api");
    fs::rename(&source, &moved).expect("a rename");
    symlink(&moved, &source).expect("a link");

    let (events, ended) = fixture.events(&["alpha/api"]);

    succeeded(&ended);
    assert_eq!(by_repository(&events), [fetched("project", "api", 1)]);
    assert_eq!(fixture.head("projects/api"), pushed);
}

#[test]
fn a_count_of_new_commits_that_fails_is_warned_and_counts_nothing() {
    let fixture = Fixture::new();
    let pushed = fixture.push("api");
    fixture.stand_in_git("case \"$*\" in 'rev-list --count'*) exit 3;; esac\nexec git \"$@\"");

    let (events, ended) = fixture.events(&["alpha/api"]);

    succeeded(&ended);
    assert_eq!(by_repository(&events), [fetched("project", "api", 0)]);
    assert_eq!(events.last(), Some(&completed(true)));
    assert!(
        ended.stderr.contains(
            "could not count the new commits of api: source checkout sync failed for api"
        ),
        "{}",
        ended.stderr
    );
    assert_eq!(fixture.head("projects/api"), pushed);
}

/// A stdout that accepts `allowed` writes and refuses every later one, counting every write it is asked for.
struct RefusingAfter {
    allowed: usize,
    asked: usize,
}

impl Write for RefusingAfter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.asked += 1;
        if self.asked > self.allowed {
            return Err(io::Error::other("the handle refuses the write"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_refused_write_ends_the_run_at_that_event_with_no_further_write() {
    // The events of this run are target_missing, fetch_started, repo_fetched, and fetch_completed.
    for allowed in 0..4 {
        let fixture = Fixture::new();
        fs::remove_dir_all(fixture.root.join("beta/api")).expect("a removal");
        fixture.record_git();
        let mut stdout = RefusingAfter { allowed, asked: 0 };

        let ended = fixture
            .invocation(&["--json", "*/api"])
            .run_with_stdout(&mut stdout);

        assert!(
            matches!(ended.termination, Termination::Internal(_)),
            "{allowed}: {:?}",
            ended.termination
        );
        assert_eq!(stdout.asked, allowed + 1, "{allowed}");
        // A refusal of an event before the run started leaves nothing fetched.
        let fetched: &[&str] = if allowed < 2 { &[] } else { &["projects/api"] };
        assert_eq!(fixture.fetched_in(), fetched, "{allowed}");
    }
}

#[test]
fn a_git_that_cannot_be_started_ends_the_run_with_no_result_and_no_completion() {
    let fixture = Fixture::new();
    let nowhere = fixture.tree.root().join("nowhere");

    let ended = fixture
        .invocation(&["--json"])
        .env("PATH", &nowhere.to_string_lossy())
        .run();

    assert!(
        matches!(ended.termination, Termination::Internal(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stdout, "{\"type\":\"fetch_started\"}\n");
}

#[test]
fn the_drift_of_the_workspace_is_noticed_before_the_run() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join("projects/stray")).expect("a directory");

    let ended = fixture.fetch(&["alpha/api"]);

    succeeded(&ended);
    assert!(ended.stderr.contains("stray"), "{}", ended.stderr);
}

#[test]
fn a_literal_environment_that_is_unknown_or_no_name_is_refused_before_any_git() {
    let fixture = Fixture::new();
    fixture.record_git();

    let unknown = fixture.fetch(&["gamma"]);
    let reserved = fixture.fetch(&["projects"]);

    assert!(
        matches!(
            &unknown.termination,
            Termination::Command(error) if matches!(
                &**error,
                CommandError::Selection(SelectionError::UnknownEnv { env, .. }) if env == "gamma"
            )
        ),
        "{:?}",
        unknown.termination
    );
    assert!(
        matches!(
            &reserved.termination,
            Termination::Command(error)
                if matches!(**error, CommandError::EnvName(EnvNameError::Reserved { .. }))
        ),
        "{:?}",
        reserved.termination
    );
    assert_eq!(fixture.calls(), Vec::new());
}

#[test]
fn a_registered_environment_that_is_not_present_has_nothing_to_fetch_and_no_missing_worktree() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join(".winter/state.toml"),
        "[env_index]\ngamma = 3\n",
    )
    .expect("a state file");

    let ended = fixture.fetch(&["gamma"]);

    succeeded(&ended);
    assert_eq!(
        (ended.stdout.as_str(), ended.stderr.as_str()),
        ("Nothing to fetch\n", "")
    );
}

#[test]
fn a_configuration_that_cannot_be_loaded_is_the_configuration_error() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join(".winter/config.toml"), "not toml [").expect("a config");

    let ended = fixture.fetch(&[]);

    assert!(
        matches!(ended.termination, Termination::Config(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stdout, "");
}

#[test]
fn standalone_fetches_each_standalone_and_fast_forwards_nothing() {
    let fixture = Fixture::new();
    let head = fixture.head("lib");
    let pushed = fixture.push("lib");
    fixture.record_git();

    let ended = fixture.fetch(&["--standalone"]);

    succeeded(&ended);
    assert_eq!(
        ended.stdout,
        "→ fetching\n[standalone/lib] up to date\n\n✓ fetch complete\n"
    );
    assert_eq!(fixture.fetched_in(), ["lib"]);
    assert_eq!(fixture.origin_main("lib"), pushed);
    assert_eq!(fixture.head("lib"), head);
}

#[test]
fn all_fetches_the_matched_projects_and_the_standalones() {
    let fixture = Fixture::new();
    fixture.push("lib");
    fixture.record_git();

    let (events, ended) = fixture.events(&["--all", "alpha/api"]);

    succeeded(&ended);
    assert_eq!(
        by_repository(&events),
        [
            fetched("project", "api", 0),
            fetched("standalone", "lib", 0)
        ]
    );
    assert_eq!(fixture.fetched_in(), ["lib", "projects/api"]);
}

#[test]
fn an_absent_standalone_is_warned_named_in_an_event_and_given_no_git() {
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.root.join("lib")).expect("a removal");
    fixture.record_git();

    let (events, ended) = fixture.events(&["--standalone"]);

    succeeded(&ended);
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
    assert_eq!(fixture.fetched_in(), Vec::<String>::new());

    let text = fixture.fetch(&["--standalone"]);

    succeeded(&text);
    assert_eq!(text.stdout, "Nothing to fetch\n");
}

#[test]
fn a_standalone_that_is_no_repository_is_warned_and_given_no_git() {
    let fixture = Fixture::new();
    // The directory stays, so a git started in it would run and be noted.
    fs::remove_dir_all(fixture.root.join("lib/.git")).expect("a removal");
    fixture.record_git();

    let (events, ended) = fixture.events(&["--standalone"]);

    succeeded(&ended);
    assert_eq!(
        events,
        [json!({
            "type": "target_missing", "env": "standalone", "repo": "lib",
            "reason": "not_a_repository",
        })]
    );
    assert_eq!(
        ended.stderr,
        "warning: standalone/lib — not a git repository\n"
    );
    assert_eq!(fixture.calls(), Vec::new());
}

#[test]
fn a_missing_worktree_is_named_before_the_run_starts() {
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.root.join("alpha/api")).expect("a removal");

    let (events, ended) = fixture.events(&["alpha"]);

    succeeded(&ended);
    assert_eq!(
        events[..2],
        [
            json!({"type": "target_missing", "env": "alpha", "repo": "api", "reason": "absent"}),
            started(),
        ]
    );
    assert_eq!(by_repository(&events), [fetched("project", "web", 0)]);
}

#[test]
fn no_project_and_no_standalone_is_nothing_to_fetch() {
    let fixture = Fixture::new();
    fixture.record_git();

    let text = fixture.fetch(&["nomatch*/*"]);
    let json = fixture.fetch(&["--json", "nomatch*/*"]);

    succeeded(&text);
    assert_eq!(
        (text.stdout.as_str(), text.stderr.as_str()),
        ("Nothing to fetch\n", "")
    );
    succeeded(&json);
    assert_eq!((json.stdout.as_str(), json.stderr.as_str()), ("", ""));
    assert_eq!(fixture.fetched_in(), Vec::<String>::new());
}

#[test]
fn the_warnings_of_a_fetch_follow_the_log_of_the_invocation() {
    let fixture = Fixture::new();

    let warned = fixture
        .invocation(&["alpha/api"])
        .env("WINTER_GIT_TIMEOUT_S", "soon")
        .run();
    let silenced = fixture
        .invocation(&["alpha/api"])
        .env("WINTER_GIT_TIMEOUT_S", "soon")
        .env("WINTER_LOG_LEVEL", "ERROR")
        .run();

    succeeded(&warned);
    assert!(
        warned.stderr.contains("WINTER_GIT_TIMEOUT_S"),
        "{}",
        warned.stderr
    );
    succeeded(&silenced);
    assert_eq!(silenced.stderr, "");
}

#[test]
fn the_refused_arguments_write_nothing_and_start_no_git() {
    let fixture = Fixture::new();
    fixture.record_git();

    let patterns = fixture.fetch(&["--standalone", "--all", "a/b/c"]);
    let both = fixture.fetch(&["--standalone", "--all"]);
    let shape = fixture.fetch(&["a/b/c"]);

    for (ended, expected) in [
        (&patterns, "PATTERNS cannot be combined with --standalone"),
        (&both, "--standalone and --all are mutually exclusive"),
    ] {
        assert!(
            matches!(&ended.termination, Termination::Command(error) if error.to_string() == expected),
            "{:?}",
            ended.termination
        );
    }
    assert!(
        matches!(
            &patterns.termination,
            Termination::Command(error)
                if matches!(**error, CommandError::Scope(ScopeError::PatternsWithStandalone))
        ),
        "{:?}",
        patterns.termination
    );
    assert!(
        matches!(
            &shape.termination,
            Termination::Command(error) if matches!(
                **error,
                CommandError::Selection(SelectionError::NotEnvRepo { .. })
            )
        ),
        "{:?}",
        shape.termination
    );
    for ended in [patterns, both, shape] {
        assert_eq!(
            (ended.stdout.as_str(), ended.termination.exit_code()),
            ("", 1)
        );
    }
    assert_eq!(fixture.calls(), Vec::new());
}
