//! The execution of a restack plan, run against the host's git in fixture workspaces.

#[path = "support/failed_spans.rs"]
mod failed_spans;
#[path = "support/programs.rs"]
mod programs;
#[path = "support/spans.rs"]
mod spans;

use std::io;
use std::ops::Deref;
use std::path::Path;
use std::sync::Mutex;

use failed_spans::Failures;
use spans::Spans;
use winter_workspace_core::{
    Call, CommandTracer, Completed, Finished, Link, NoTrace, OsFiles, OsPrograms, Outcome,
    PinPorts, Plan, Report, RestackConflict, RunPrograms, Stop, execute, plan, rebasing,
    restack_chain,
};
use winter_workspace_test_support::{CommitSpec, StackedEnvs};

/// The git port of a fixture, which records the arguments of each call.
struct Recording {
    git: OsPrograms,
    calls: Mutex<Vec<String>>,
}

impl RunPrograms for Recording {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let args: Vec<_> = call.args.iter().map(|arg| arg.to_string_lossy()).collect();
        self.calls.lock().expect("the calls").push(args.join(" "));
        self.git.run(call)
    }
}

/// The stacked environments, with the program port of their tree.
struct Fixture {
    envs: StackedEnvs,
    programs: Recording,
}

impl Deref for Fixture {
    type Target = StackedEnvs;

    fn deref(&self) -> &StackedEnvs {
        &self.envs
    }
}

/// A workspace with a worktree of each of `projects` in the environments `lower` and `upper`, each on a branch
/// of its environment's name at `origin/main`.
fn at_main(projects: &[&str]) -> Fixture {
    let config: String = projects
        .iter()
        .map(|project| format!("[[project_repository]]\nname = \"{project}\"\n\n"))
        .collect();
    let envs = StackedEnvs::at_main(&config, projects);
    let programs = Recording {
        git: programs::pinned(&envs.tree),
        calls: Mutex::default(),
    };
    Fixture { envs, programs }
}

/// `at_main`, with `lower` one commit above `main` and `upper` one commit above `lower`, in every project.
fn stacked(projects: &[&str]) -> Fixture {
    let f = at_main(projects);
    for repo in projects {
        f.stack(repo);
    }
    f
}

impl Fixture {
    /// The commit each environment is at in `repo`, `lower` first.
    fn tips(&self, repo: &str) -> [String; 2] {
        ["lower", "upper"].map(|env| self.sha(env, repo, &format!("refs/heads/{env}")))
    }

    /// The branch `HEAD` is on; fails when it is detached.
    fn head(&self, env: &str, repo: &str) -> String {
        self.out(env, repo, &["symbolic-ref", "HEAD"])
    }

    /// The subjects and the changed files of `from..to`.
    fn beyond(&self, repo: &str, from: &str, to: &str) -> (String, String) {
        let range = format!("{from}..{to}");
        (
            self.out("lower", repo, &["log", "--format=%s", &range]),
            self.out("lower", repo, &["diff", "--name-only", from, to]),
        )
    }

    /// Commits `content` to each of `files` as one commit of the worktree at `path`, and answers it.
    fn write(&self, path: &Path, message: &str, files: &[&str], content: &str) -> String {
        let spec = CommitSpec {
            message: message.to_owned(),
            files: files
                .iter()
                .map(|&file| (file.to_owned(), content.as_bytes().to_vec()))
                .collect(),
            ..CommitSpec::default()
        };
        self.git().commit(path, &spec).expect("a commit")
    }

    /// Commits `content` to `file` on the branch the clone of `repo` is on.
    fn write_main(&self, repo: &str, file: &str, content: &str) -> String {
        self.write(&self.clone_of(repo), file, &[file], content)
    }

    fn in_clone(&self, repo: &str, args: &[&str]) {
        self.git()
            .run(&self.clone_of(repo), args)
            .expect("git in the clone");
    }

    /// Lands `lower` on `main` as one new commit.
    fn squash_land(&self, repo: &str) {
        self.in_clone(repo, &["merge", "--squash", "lower"]);
        self.in_clone(repo, &["commit", "-m", "landed"]);
    }

    fn links(&self, typed: &[&str], cut: Option<&str>) -> Vec<Link> {
        let tokens: Vec<String> = typed.iter().map(|&token| token.to_owned()).collect();
        let chain = restack_chain(&tokens, cut.map(str::to_owned)).expect("a chain");
        match plan(&self.ports(&NoTrace), &self.root, &chain).expect("a plan") {
            Plan::Links { links, .. } => links,
            refused @ Plan::Refused(_) => panic!("refused: {refused:?}"),
        }
    }

    fn ports<'f>(&'f self, tracer: &'f dyn CommandTracer) -> PinPorts<'f> {
        PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &self.programs,
            tracer,
        }
    }

    fn execute(&self, links: &[Link]) -> Report {
        execute(&self.ports(&NoTrace), &self.root, links)
    }

    /// Plans the chain and runs the plan.
    fn restack(&self, typed: &[&str], cut: Option<&str>) -> Report {
        self.execute(&self.links(typed, cut))
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.programs.calls.lock().expect("the calls"))
    }

    /// Holds the lock of the index of the worktree, so that no git can write it.
    fn lock_index(&self, env: &str, repo: &str) {
        let lock = self.out(env, repo, &["rev-parse", "--git-path", "index.lock"]);
        std::fs::write(self.worktree(env, repo).join(lock), "").expect("a lock");
    }
}

fn done(env: &str, repo: &str, result: Outcome) -> Completed {
    Completed {
        env: env.to_owned(),
        repo_name: repo.to_owned(),
        result,
    }
}

/// The report of a whole plan that ran, with the same outcome for every repository of each link.
fn whole(links: &[(&str, Outcome)], projects: &[&str]) -> Report {
    let completed = links
        .iter()
        .flat_map(|&(env, result)| projects.iter().map(move |repo| done(env, repo, result)))
        .collect();
    Report {
        completed,
        stop: None,
        remaining: Vec::new(),
    }
}

/// The subjects and files of an env that holds its one commit of `file` and nothing else.
fn own(file: &str) -> (String, String) {
    (file.to_owned(), file.to_owned())
}

const BOTH: [&str; 2] = ["web", "api"];
const REBASED: [(&str, Outcome); 2] = [("lower", Outcome::Rebased), ("upper", Outcome::Rebased)];
const UP_TO_DATE: [(&str, Outcome); 2] =
    [("lower", Outcome::UpToDate), ("upper", Outcome::UpToDate)];

#[test]
fn after_base_is_amended_each_env_holds_its_own_commits_alone_on_its_new_base() {
    let f = at_main(&BOTH);
    for repo in BOTH {
        f.write_main(repo, "base.txt", "first\n");
        f.out("lower", repo, &["merge", "--ff-only", "main"]);
        f.stack(repo);
        std::fs::write(f.clone_of(repo).join("base.txt"), "amended\n").expect("a file");
        f.in_clone(repo, &["commit", "-a", "--amend", "-m", "amended"]);
    }

    let report = f.restack(&["upper", "lower", "main"], None);

    assert_eq!(report, whole(&REBASED, &BOTH));
    for repo in BOTH {
        assert_eq!(f.beyond(repo, "main", "lower"), own("lower.txt"));
        assert_eq!(f.beyond(repo, "lower", "upper"), own("upper.txt"));
        assert_eq!(f.out("upper", repo, &["show", "upper:base.txt"]), "amended");
    }
}

#[test]
fn a_link_already_on_its_predecessor_is_up_to_date_and_its_tip_does_not_move() {
    let f = stacked(&BOTH);
    let before = BOTH.map(|repo| f.tips(repo));

    let report = f.restack(&["upper", "lower", "main"], None);

    assert_eq!(report, whole(&UP_TO_DATE, &BOTH));
    assert_eq!(BOTH.map(|repo| f.tips(repo)), before);
}

#[test]
fn an_env_with_no_commits_past_its_boundary_moves_to_the_new_base_and_stays_on_its_branch() {
    let f = at_main(&BOTH);
    let moved = BOTH.map(|repo| f.commit_main(repo, "moved.txt"));

    let report = f.restack(&["lower", "main"], None);

    assert_eq!(report, whole(&[("lower", Outcome::Rebased)], &BOTH));
    for (repo, moved) in BOTH.into_iter().zip(moved) {
        assert_eq!(f.head("lower", repo), "refs/heads/lower");
        assert_eq!(f.sha("lower", repo, "lower"), moved);
    }
}

#[test]
fn a_cut_at_the_tip_of_a_squash_landed_branch_replays_the_dependants_own_commits_alone() {
    let f = stacked(&BOTH);
    for repo in BOTH {
        f.squash_land(repo);
    }

    let report = f.restack(&["upper", "main"], Some("lower"));

    assert_eq!(report, whole(&[("upper", Outcome::Rebased)], &BOTH));
    for repo in BOTH {
        assert_eq!(f.beyond(repo, "main", "upper"), own("upper.txt"));
    }
}

#[test]
fn a_tag_of_the_name_of_an_env_is_not_moved_and_the_env_branch_stays_attached() {
    let f = stacked(&BOTH);
    // Each tag is on the new base, so a tip read through the tag would find the env up to date.
    let tagged = BOTH.map(|repo| {
        let at = f.commit_main(repo, "moved.txt");
        for env in ["lower", "upper"] {
            f.out("lower", repo, &["tag", env, &at]);
        }
        at
    });

    let report = f.restack(&["upper", "lower", "main"], None);

    assert_eq!(report, whole(&REBASED, &BOTH));
    for (repo, at) in BOTH.into_iter().zip(tagged) {
        for env in ["lower", "upper"] {
            assert_eq!(f.sha(env, repo, &format!("refs/tags/{env}")), at);
            assert_eq!(f.head(env, repo), format!("refs/heads/{env}"));
        }
        let lower = f.beyond(repo, "main", "refs/heads/lower");
        assert_eq!(lower, own("lower.txt"));
        let upper = f.beyond(repo, "refs/heads/lower", "refs/heads/upper");
        assert_eq!(upper, own("upper.txt"));
    }
}

#[test]
fn a_conflict_stops_the_run_and_leaves_its_repository_mid_rebase() {
    let projects = ["web", "api", "db"];
    let f = stacked(&projects);
    f.commit_main("web", "moved.txt");
    f.commit_main("db", "moved.txt");
    // The commit that conflicts is below the tip of `lower`, and conflicts in two files.
    let worktree = f.worktree("lower", "api");
    let paired = ["left.txt", "right.txt"];
    let replayed = f.write(&worktree, "paired", &paired, "lower\n");
    f.commit("lower", "api", "later.txt");
    for file in paired {
        f.write_main("api", file, "main\n");
    }
    let links = f.links(&["upper", "lower", "main"], None);
    let untouched = [f.tips("db"), f.tips("api")];
    let upper = f.tips("web")[1].clone();
    let spans = Spans::default();

    let mut report = execute(&f.ports(&spans), &f.root, &links);

    let Some(Stop::Conflict(conflict)) = &mut report.stop else {
        panic!("no conflict: {report:?}");
    };
    conflict.replayed_commit = f.sha("lower", "api", &conflict.replayed_commit);
    let expected = Report {
        completed: vec![done("lower", "web", Outcome::Rebased)],
        stop: Some(Stop::Conflict(RestackConflict {
            env: "lower".to_owned(),
            predecessor: "main".to_owned(),
            repo_name: "api".to_owned(),
            replayed_commit: replayed,
            conflicted_paths: paired.map(str::to_owned).to_vec(),
        })),
        remaining: links.clone(),
    };
    assert_eq!(report, expected);
    let ports = f.ports(&NoTrace);
    assert!(rebasing(&ports, "api", &f.worktree("lower", "api")).expect("a read"));
    assert_eq!([f.tips("db"), f.tips("api")], untouched);
    assert_eq!(f.tips("web")[1], upper);
    let rebases = spans.0.lock().expect("the spans");
    let rebases: Vec<_> = rebases
        .iter()
        .filter(|(name, _)| name == "git rebase")
        .map(|(_, attributes)| attributes[0].1.as_str())
        .collect();
    assert_eq!(rebases, BOTH);
}

#[test]
fn a_conflict_of_the_apply_backend_is_a_conflict_naming_the_replayed_commit() {
    let f = stacked(&["api"]);
    f.out("lower", "api", &["config", "rebase.backend", "apply"]);
    f.write_main("api", "lower.txt", "other\n");
    let replayed = f.sha("lower", "api", "lower");

    let report = f.restack(&["lower", "main"], None);

    let Some(Stop::Conflict(conflict)) = report.stop else {
        panic!("no conflict: {:?}", report.stop);
    };
    assert_eq!(conflict.replayed_commit, replayed);
    assert_eq!(conflict.conflicted_paths, ["lower.txt"]);
    let apply = f.out("lower", "api", &["rev-parse", "--git-path", "rebase-apply"]);
    assert!(f.worktree("lower", "api").join(apply).is_dir());
}

#[test]
fn a_conflict_marks_no_span_failed() {
    let f = stacked(&["api"]);
    f.write_main("api", "lower.txt", "other\n");
    let links = f.links(&["upper", "lower", "main"], None);
    let failures = Failures::default();

    let report = execute(&f.ports(&failures), &f.root, &links);

    assert!(matches!(report.stop, Some(Stop::Conflict(_))), "{report:?}");
    assert_eq!(*failures.0.lock().expect("the failures"), []);
}

#[test]
fn a_rebase_that_cannot_lock_the_index_is_a_failure_and_marks_its_span() {
    let f = stacked(&BOTH);
    for repo in BOTH {
        f.commit_main(repo, "moved.txt");
    }
    let links = f.links(&["upper", "lower", "main"], None);
    f.lock_index("lower", "api");
    let failures = Failures::default();

    let report = execute(&f.ports(&failures), &f.root, &links);

    assert_eq!(report.completed, [done("lower", "web", Outcome::Rebased)]);
    assert_eq!(report.remaining, links);
    let Some(Stop::Failure(failure)) = report.stop else {
        panic!("no failure: {:?}", report.stop);
    };
    assert_eq!(
        (failure.env.as_str(), failure.repo_name.as_str()),
        ("lower", "api")
    );
    let message = &failure.message;
    assert!(message.starts_with("rebase failed for api\n"), "{message}");
    assert!(message.contains("\n  stderr: "), "{message}");
    assert!(message.contains("index.lock"), "{message}");
    assert_eq!(
        *failures.0.lock().expect("the failures"),
        [("git rebase".to_owned(), "RepoError".to_owned())]
    );
}

#[test]
fn a_predecessor_deleted_after_planning_is_a_failure_naming_the_ref() {
    let f = stacked(&BOTH);
    for repo in BOTH {
        f.in_clone(repo, &["branch", "release", "main"]);
    }
    let links = f.links(&["lower", "release"], None);
    f.in_clone("web", &["branch", "-D", "release"]);

    let report = f.execute(&links);

    let Some(Stop::Failure(failure)) = &report.stop else {
        panic!("no failure: {report:?}");
    };
    let expected = format!(
        "unresolvable ref 'release' at {}: not a branch, tag, or commit SHA",
        f.worktree("lower", "web").display()
    );
    assert_eq!(failure.message, expected);
    assert_eq!(report.completed, []);
    assert_eq!(report.remaining, links);
}

#[test]
fn base_with_a_token_rebases_each_bottom_env_onto_its_own_main_branch() {
    let f = stacked(&BOTH);
    let config = "[[project_repository]]\nname = \"web\"\n\n\
        [[project_repository]]\nname = \"api\"\nmain_branch = \"trunk\"\n";
    std::fs::write(f.root.join(".winter/config.toml"), config).expect("a configuration");
    f.in_clone("api", &["switch", "-c", "trunk"]);
    let trunk = f.commit_main("api", "trunk.txt");
    let main = f.commit_main("web", "main.txt");

    let report = f.restack(&["lower", "{main}"], None);

    assert_eq!(report, whole(&[("lower", Outcome::Rebased)], &BOTH));
    assert_eq!(f.sha("lower", "web", "lower^"), main);
    assert_eq!(f.sha("lower", "api", "lower^"), trunk);
}

#[test]
fn a_run_after_a_resolved_conflict_finds_every_finished_repository_up_to_date() {
    let f = stacked(&BOTH);
    f.commit_main("web", "moved.txt");
    // The commit of `upper` in `api` conflicts with one of `main`, and that of `lower` does not.
    f.write_main("api", "upper.txt", "other\n");
    let planned = f.links(&["upper", "lower", "main"], None);
    let report = f.execute(&planned);
    let Some(Stop::Conflict(conflict)) = &report.stop else {
        panic!("no conflict: {report:?}");
    };
    assert_eq!(
        (conflict.env.as_str(), conflict.repo_name.as_str()),
        ("upper", "api")
    );
    assert_eq!(report.remaining, planned[1..]);
    std::fs::write(f.worktree("upper", "api").join("upper.txt"), "both\n").expect("a file");
    f.out("upper", "api", &["add", "upper.txt"]);
    f.out(
        "upper",
        "api",
        &["-c", "core.editor=true", "rebase", "--continue"],
    );
    let before = BOTH.map(|repo| f.tips(repo));
    let links = f.links(&["upper", "lower", "main"], None);
    f.calls();

    let again = f.execute(&links);

    assert_eq!(again, whole(&UP_TO_DATE, &BOTH));
    assert_eq!(BOTH.map(|repo| f.tips(repo)), before);
    for repo in BOTH {
        assert_eq!(f.beyond(repo, "main", "lower"), own("lower.txt"));
        assert_eq!(f.beyond(repo, "lower", "upper"), own("upper.txt"));
    }
    assert_eq!(f.out("upper", "api", &["show", "upper:upper.txt"]), "both");
    assert_eq!(
        f.out("upper", "web", &["show", "upper:upper.txt"]),
        "upper.txt"
    );
    let calls = f.calls();
    assert!(
        !calls.iter().any(|call| call.starts_with("rebase")),
        "{calls:?}"
    );
}

#[test]
fn a_cut_already_replayed_is_up_to_date_on_the_next_run() {
    let f = stacked(&BOTH);
    for repo in BOTH {
        f.squash_land(repo);
    }
    let first = f.restack(&["upper", "main"], Some("lower"));
    assert_eq!(first, whole(&[("upper", Outcome::Rebased)], &BOTH));

    let again = f.restack(&["upper", "main"], Some("lower"));

    assert_eq!(again, whole(&[("upper", Outcome::UpToDate)], &BOTH));
    for repo in BOTH {
        assert_eq!(f.beyond(repo, "main", "upper"), own("upper.txt"));
        assert_eq!(
            f.out("upper", repo, &["show", "upper:upper.txt"]),
            "upper.txt"
        );
    }
}

#[test]
fn a_cut_contained_in_base_is_reported_rebased_again_with_its_tip_unchanged() {
    let f = stacked(&BOTH);
    for repo in BOTH {
        f.in_clone(repo, &["merge", "--ff-only", "lower"]);
        f.commit_main(repo, "moved.txt");
    }
    let first = f.restack(&["upper", "main"], Some("lower"));
    assert_eq!(first, whole(&[("upper", Outcome::Rebased)], &BOTH));
    let before = BOTH.map(|repo| f.tips(repo));

    let again = f.restack(&["upper", "main"], Some("lower"));

    assert_eq!(again, whole(&[("upper", Outcome::Rebased)], &BOTH));
    assert_eq!(BOTH.map(|repo| f.tips(repo)), before);
    for repo in BOTH {
        assert_eq!(f.beyond(repo, "main", "upper"), own("upper.txt"));
        assert_eq!(
            f.out("upper", repo, &["show", "upper:upper.txt"]),
            "upper.txt"
        );
    }
}

#[test]
fn a_run_pushes_nothing_and_leaves_the_upstream_of_each_env_as_it_was() {
    let f = stacked(&BOTH);
    for repo in BOTH {
        for env in ["lower", "upper"] {
            f.out(
                env,
                repo,
                &["config", &format!("branch.{env}.remote"), "origin"],
            );
            let merge = format!("branch.{env}.merge");
            f.out(env, repo, &["config", &merge, "refs/heads/main"]);
        }
        f.commit_main(repo, "moved.txt");
    }
    let upstreams =
        || BOTH.map(|repo| f.out("lower", repo, &["config", "--get-regexp", "^branch\\."]));
    let before = upstreams();
    let links = f.links(&["upper", "lower", "main"], None);
    f.calls();

    let report = f.execute(&links);

    assert_eq!(report, whole(&REBASED, &BOTH));
    assert_eq!(upstreams(), before);
    let calls = f.calls();
    assert!(
        calls.iter().any(|call| call.starts_with("rebase")),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("push")),
        "{calls:?}"
    );
}
