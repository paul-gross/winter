//! The plan of a restack, run against the host's git in fixture workspaces.

#[path = "support/programs.rs"]
mod programs;

use std::path::PathBuf;

use winter_workspace_core::{
    Link, LinkRepo, NoTrace, OsFiles, OsPrograms, PinPorts, Plan, PlanRefusal, Refusal,
    RestackError, Source, plan, restack_chain,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot};

/// `web` before `api`, so that configuration order and sorted order differ.
const CONFIG: &str = "[[project_repository]]\nname = \"web\"\n\n\
    [[project_repository]]\nname = \"api\"\n\n\
    [[project_repository]]\nname = \"tools\"\npinned = true\n";

struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    root: PathBuf,
}

fn commit(file: &str) -> CommitSpec {
    CommitSpec {
        message: file.to_owned(),
        files: vec![(file.to_owned(), format!("{file}\n").into_bytes())],
        ..CommitSpec::default()
    }
}

/// A workspace with a worktree of each project in the environments `lower` and `upper`, each on a branch of
/// its environment's name at `origin/main`.
fn at_main() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(CONFIG);
    for project in ["web", "api", "tools"] {
        builder = builder.seeded_project(project, &["lower", "upper"]);
    }
    let root = builder.build().expect("a workspace").root;
    let programs = programs::pinned(&tree);
    Fixture {
        tree,
        programs,
        root,
    }
}

/// `at_main`, with `lower` one commit above `main` and `upper` one commit above `lower`, in `web` and `api`.
fn stacked() -> Fixture {
    let f = at_main();
    for repo in ["web", "api"] {
        f.stack(repo);
    }
    f
}

impl Fixture {
    fn git(&self) -> Git<'_> {
        Git::new(&self.tree).expect("git")
    }

    fn worktree(&self, env: &str, repo: &str) -> PathBuf {
        self.root.join(env).join(repo)
    }

    fn out(&self, env: &str, repo: &str, args: &[&str]) -> String {
        let out = self.git().run(&self.worktree(env, repo), args);
        out.expect("git output").trim().to_owned()
    }

    fn sha(&self, env: &str, repo: &str, rev: &str) -> String {
        self.out(env, repo, &["rev-parse", rev])
    }

    /// Commits the new file `file` in the worktree and answers the commit.
    fn commit(&self, env: &str, repo: &str, file: &str) -> String {
        self.git()
            .commit(&self.worktree(env, repo), &commit(file))
            .expect("a commit")
    }

    /// Commits `file` on `main`, in the clone of `repo`, and answers the commit.
    fn commit_main(&self, repo: &str, file: &str) -> String {
        self.git()
            .commit(&self.root.join("projects").join(repo), &commit(file))
            .expect("a commit")
    }

    /// A commit on no environment's branch, made on `main`'s first commit and held by the branch `side`.
    fn side(&self, repo: &str) -> String {
        let clone = self.root.join("projects").join(repo);
        let spec = CommitSpec {
            branch: Some("side".to_owned()),
            ..commit("side.txt")
        };
        let git = self.git();
        git.run(&clone, &["branch", "side"]).expect("a branch");
        let made = git.commit(&clone, &spec).expect("a commit");
        git.run(&clone, &["switch", "main"]).expect("main");
        made
    }

    fn stack(&self, repo: &str) {
        self.commit("lower", repo, "lower.txt");
        self.out("upper", repo, &["merge", "--ff-only", "lower"]);
        self.commit("upper", repo, "upper.txt");
    }

    /// `lower` one commit above `main`, and `upper` one above `lower` with a reflog that keeps its creation
    /// alone, so that the fork point of `lower` from `upper` is not the tip of `lower`.
    fn backwards(&self, repo: &str) {
        self.stack(repo);
        for _ in 0..2 {
            self.out("upper", repo, &["reflog", "delete", "refs/heads/upper@{0}"]);
        }
    }

    fn plan(&self, typed: &[&str], cut: Option<&str>) -> Result<Plan, RestackError> {
        let tokens: Vec<String> = typed.iter().map(|&token| token.to_owned()).collect();
        let chain = restack_chain(&tokens, cut.map(str::to_owned)).expect("a chain");
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &self.programs,
            tracer: &NoTrace,
        };
        plan(&ports, &self.root, &chain)
    }

    fn refusals(&self, typed: &[&str], cut: Option<&str>) -> Vec<PlanRefusal> {
        match self.plan(typed, cut).expect("a plan") {
            Plan::Refused(refusals) => refusals,
            links @ Plan::Links { .. } => panic!("not refused: {links:?}"),
        }
    }

    fn links(&self, typed: &[&str], cut: Option<&str>) -> Vec<Link> {
        match self.plan(typed, cut).expect("a plan") {
            Plan::Links { links, .. } => links,
            refused @ Plan::Refused(_) => panic!("refused: {refused:?}"),
        }
    }
}

fn refusal(
    result: Refusal,
    (env, predecessor): (&str, &str),
    repos: &[&str],
    element: Option<&str>,
) -> PlanRefusal {
    PlanRefusal {
        result,
        env: env.to_owned(),
        predecessor: predecessor.to_owned(),
        repos: repos.iter().map(|&repo| repo.to_owned()).collect(),
        element: element.map(str::to_owned),
    }
}

fn replayed(repo: &str, boundary: &str, source: Source, pred_ref: &str) -> LinkRepo {
    LinkRepo {
        repo_name: repo.to_owned(),
        boundary: Some(boundary.to_owned()),
        source: Some(source),
        pred_ref: pred_ref.to_owned(),
    }
}

fn skipped(repo: &str, pred_ref: &str) -> LinkRepo {
    LinkRepo {
        repo_name: repo.to_owned(),
        boundary: None,
        source: None,
        pred_ref: pred_ref.to_owned(),
    }
}

/// The repository `repo` of the link `link`.
fn of<'l>(link: &'l Link, repo: &str) -> &'l LinkRepo {
    link.repos
        .iter()
        .find(|found| found.repo_name == repo)
        .expect("a repository of the link")
}

const UPPER: (&str, &str) = ("upper", "lower");
const LOWER: (&str, &str) = ("lower", "main");
const BOTH: [&str; 2] = ["api", "web"];

#[test]
fn a_plan_holds_the_root_and_the_links_bottom_first_without_the_pinned_project() {
    let f = stacked();
    let link = |env: &str, predecessor: &str, pred_ref: &str, boundary: &str| Link {
        env: env.to_owned(),
        predecessor: predecessor.to_owned(),
        repos: ["web", "api"]
            .map(|repo| {
                let boundary = f.sha("lower", repo, boundary);
                replayed(repo, &boundary, Source::ForkPoint, pred_ref)
            })
            .to_vec(),
    };

    let found = f.plan(&["upper", "lower", "{main}"], None).expect("a plan");

    assert_eq!(
        found,
        Plan::Links {
            root: f.root.clone(),
            links: vec![
                link("lower", "{main}", "main", "main"),
                link("upper", "lower", "refs/heads/lower", "lower"),
            ],
        }
    );
}

#[test]
fn an_env_no_repository_has_is_a_missing_ref_naming_it() {
    let f = stacked();

    let found = f.refusals(&["ghost", "lower", "main"], None);

    let missing = refusal(Refusal::MissingRef, ("ghost", "lower"), &[], Some("ghost"));
    assert_eq!(found, [missing]);
}

#[test]
fn a_base_no_participating_repository_has_is_a_missing_ref_naming_it_as_typed() {
    let f = stacked();
    let base = "origin/{main}-gone";

    let found = f.refusals(&["upper", "lower", base], None);

    let missing = refusal(Refusal::MissingRef, ("lower", base), &[], Some(base));
    assert_eq!(found, [missing]);
}

#[test]
fn a_base_that_one_participating_repository_has_is_not_missing() {
    let f = stacked();
    let main = f.sha("lower", "web", "main");
    f.out("lower", "web", &["branch", "only-web", "main"]);

    let links = f.links(&["upper", "lower", "only-web"], None);

    let held = replayed("web", &main, Source::ForkPoint, "only-web");
    assert_eq!(links[0].repos, [held, skipped("api", "only-web")]);
}

#[test]
fn a_bottom_env_no_repository_has_does_not_make_base_missing() {
    let f = stacked();

    let found = f.refusals(&["ghost", "main"], None);

    let link = ("ghost", "main");
    let missing = refusal(Refusal::MissingRef, link, &[], Some("ghost"));
    assert_eq!(found, [missing]);
}

#[test]
fn a_tracked_change_is_dirty_and_an_untracked_file_is_not() {
    let f = stacked();
    std::fs::write(f.worktree("lower", "web").join("new.txt"), "new\n").expect("a file");
    assert_eq!(f.links(&["upper", "lower", "main"], None).len(), 2);
    for repo in ["web", "api"] {
        std::fs::write(f.worktree("upper", repo).join("README"), "changed\n").expect("a file");
    }

    let found = f.refusals(&["upper", "lower", "main"], None);

    assert_eq!(found, [refusal(Refusal::Dirty, UPPER, &BOTH, None)]);
}

#[test]
fn a_stopped_rebase_is_in_progress_and_leaves_head_detached() {
    let f = stacked();
    for repo in ["web", "api"] {
        let worktree = f.worktree("upper", repo);
        f.git()
            .run(&worktree, &["rebase", "-x", "false", "HEAD~1"])
            .expect_err("a stopped rebase");
    }

    let found = f.refusals(&["upper", "lower", "main"], None);

    assert_eq!(
        found,
        [
            refusal(Refusal::RebaseInProgress, UPPER, &BOTH, None),
            refusal(Refusal::DetachedHead, UPPER, &BOTH, None),
        ]
    );
}

#[test]
fn a_head_that_is_detached_or_on_another_branch_is_a_detached_head() {
    let f = stacked();
    f.out("upper", "web", &["switch", "--detach"]);
    f.out("upper", "api", &["switch", "-c", "elsewhere"]);

    let found = f.refusals(&["upper", "lower", "main"], None);

    assert_eq!(found, [refusal(Refusal::DetachedHead, UPPER, &BOTH, None)]);
}

#[test]
fn after_the_predecessor_is_amended_the_boundary_is_its_old_tip() {
    let f = stacked();
    let old = f.sha("lower", "api", "lower");
    f.out("lower", "api", &["commit", "--amend", "-m", "amended"]);

    let links = f.links(&["upper", "lower", "main"], None);

    let expected = replayed("api", &old, Source::ForkPoint, "refs/heads/lower");
    assert_eq!(of(&links[1], "api"), &expected);
}

#[test]
fn a_link_with_no_fork_point_is_an_unknown_boundary_though_a_merge_base_exists() {
    let f = stacked();
    f.out("lower", "api", &["commit", "--amend", "-m", "amended"]);
    f.out(
        "lower",
        "api",
        &["reflog", "expire", "--expire=all", "refs/heads/lower"],
    );
    f.out("upper", "api", &["merge-base", "lower", "upper"]);

    let found = f.refusals(&["upper", "lower", "main"], None);

    let unknown = refusal(Refusal::UnknownBoundary, UPPER, &["api"], None);
    assert_eq!(found, [unknown]);
}

#[test]
fn a_cut_in_the_env_is_the_boundary_of_the_bottom_link_alone() {
    let f = stacked();
    let cuts = ["web", "api"].map(|repo| {
        let cut = f.sha("lower", repo, "lower");
        f.out("lower", repo, &["branch", "cut", &cut]);
        f.commit("lower", repo, "more.txt");
        // `main` moves past `lower`, so the cut is admitted by being in the env alone.
        f.commit_main(repo, "moved.txt");
        cut
    });

    let links = f.links(&["upper", "lower", "main"], Some("cut"));

    for (repo, cut) in ["web", "api"].into_iter().zip(cuts) {
        f.out(
            "lower",
            repo,
            &["merge-base", "--is-ancestor", &cut, "lower"],
        );
        let bottom = replayed(repo, &cut, Source::Cut, "main");
        let upper = replayed(repo, &cut, Source::ForkPoint, "refs/heads/lower");
        assert_eq!(of(&links[0], repo), &bottom);
        assert_eq!(of(&links[1], repo), &upper);
    }
}

#[test]
fn base_and_the_cut_read_in_each_repository_with_its_own_main_branch() {
    let f = stacked();
    let config = CONFIG.replace(
        "name = \"api\"\n",
        "name = \"api\"\nmain_branch = \"trunk\"\n",
    );
    std::fs::write(f.root.join(".winter/config.toml"), config).expect("a configuration");
    f.out("lower", "api", &["branch", "trunk", "main"]);
    let cut = |repo: &str, branch: &str| {
        let at = f.sha("lower", repo, "lower");
        f.out("lower", repo, &["branch", branch, &at]);
        at
    };
    let (web, api) = (cut("web", "cut-main"), cut("api", "cut-trunk"));

    let links = f.links(&["upper", "lower", "{main}"], Some("cut-{main}"));

    let expected = [
        replayed("web", &web, Source::Cut, "main"),
        replayed("api", &api, Source::Cut, "trunk"),
    ];
    assert_eq!(links[0].repos, expected);
}

#[test]
fn a_cut_outside_an_env_that_is_past_its_predecessor_is_still_the_boundary() {
    let f = stacked();
    let side = f.side("api");
    f.side("web");

    let links = f.links(&["upper", "lower", "main"], Some("side"));

    assert_eq!(
        of(&links[0], "api"),
        &replayed("api", &side, Source::Cut, "main")
    );
}

#[test]
fn a_cut_neither_in_the_env_nor_passed_is_not_an_ancestor() {
    let f = stacked();
    for repo in ["web", "api"] {
        f.side(repo);
        f.commit_main(repo, "moved.txt");
    }

    let found = f.refusals(&["upper", "lower", "main"], Some("side"));

    let not = refusal(Refusal::CutNotAncestor, LOWER, &BOTH, None);
    assert_eq!(found, [not]);
}

#[test]
fn a_cut_that_does_not_resolve_is_a_missing_ref_listed_before_one_that_is_not_an_ancestor() {
    let f = stacked();
    f.side("web");
    f.commit_main("web", "moved.txt");

    let found = f.refusals(&["upper", "lower", "main"], Some("side"));

    assert_eq!(
        found,
        [
            refusal(Refusal::MissingRef, LOWER, &["api"], Some("--cut")),
            refusal(Refusal::CutNotAncestor, LOWER, &["web"], None),
        ]
    );
}

#[test]
fn a_chain_typed_bottom_first_is_in_inverted_order() {
    let f = at_main();
    f.backwards("web");
    f.backwards("api");

    let found = f.refusals(&["lower", "upper", "main"], None);

    let link = ("lower", "upper");
    assert_eq!(found, [refusal(Refusal::InvertedOrder, link, &BOTH, None)]);
}

#[test]
fn a_link_where_an_env_tip_equals_its_boundary_is_not_inverted() {
    let f = at_main();
    f.stack("web");
    f.backwards("api");

    let links = f.links(&["lower", "upper", "main"], None);

    let tip = f.sha("lower", "web", "lower");
    let expected = replayed("web", &tip, Source::ForkPoint, "refs/heads/upper");
    assert_eq!(of(&links[1], "web"), &expected);
}

#[test]
fn a_link_where_an_env_is_at_its_predecessor_tip_is_not_inverted() {
    let f = stacked();
    for repo in ["web", "api"] {
        let cut = f.sha("lower", repo, "main");
        f.out("lower", repo, &["branch", "cut", &cut]);
        let clone = f.root.join("projects").join(repo);
        f.git()
            .run(&clone, &["merge", "--ff-only", "lower"])
            .expect("main at lower");
    }

    let links = f.links(&["lower", "main"], Some("cut"));

    for repo in ["web", "api"] {
        assert_eq!(f.sha("lower", repo, "lower"), f.sha("lower", repo, "main"));
        let cut = f.sha("lower", repo, "cut");
        let expected = replayed(repo, &cut, Source::Cut, "main");
        assert_eq!(of(&links[0], repo), &expected);
    }
}

#[test]
fn a_tag_of_the_name_of_an_env_changes_neither_participation_nor_a_boundary() {
    let f = stacked();
    f.out("upper", "web", &["switch", "--detach"]);
    f.out("upper", "web", &["branch", "-D", "upper"]);
    f.out("upper", "web", &["switch", "-c", "elsewhere"]);
    let before = f.plan(&["upper", "lower", "main"], None).expect("a plan");
    assert!(matches!(before, Plan::Links { .. }), "{before:?}");
    for repo in ["web", "api"] {
        let side = f.side(repo);
        for env in ["lower", "upper"] {
            f.out("lower", repo, &["tag", env, &side]);
        }
    }

    let after = f.plan(&["upper", "lower", "main"], None).expect("a plan");

    assert_eq!(after, before);
}

#[test]
fn a_repository_without_the_env_branch_of_a_link_is_skipped_in_that_link_alone() {
    let f = stacked();
    let main = f.sha("lower", "web", "main");
    let clone = f.root.join("projects").join("web");
    let git = f.git();
    let worktree = f.worktree("upper", "web");
    let at = worktree.to_str().expect("UTF-8");
    git.run(&clone, &["worktree", "remove", at])
        .expect("removed");
    git.run(&clone, &["branch", "-D", "upper"])
        .expect("deleted");

    let links = f.links(&["upper", "lower", "main"], None);

    assert_eq!(of(&links[1], "web"), &skipped("web", "refs/heads/lower"));
    assert!(of(&links[1], "api").boundary.is_some());
    let bottom = replayed("web", &main, Source::ForkPoint, "main");
    assert_eq!(of(&links[0], "web"), &bottom);
}

#[test]
fn every_refusal_is_listed_top_link_first_and_nothing_changes() {
    let f = stacked();
    f.out("lower", "api", &["commit", "--amend", "-m", "amended"]);
    f.out(
        "lower",
        "api",
        &["reflog", "expire", "--expire=all", "refs/heads/lower"],
    );
    std::fs::write(f.worktree("lower", "web").join("README"), "changed\n").expect("a file");
    let before = snapshot(f.tree.root());

    let found = f.refusals(&["upper", "lower", "main"], None);

    assert_eq!(
        found,
        [
            refusal(Refusal::UnknownBoundary, UPPER, &["api"], None),
            refusal(Refusal::Dirty, LOWER, &["web"], None),
        ]
    );
    assert_eq!(snapshot(f.tree.root()), before);
}

#[test]
fn a_status_git_cannot_read_ends_the_plan_as_the_repo_error() {
    let f = stacked();
    let index = f.out("upper", "web", &["rev-parse", "--git-path", "index"]);
    std::fs::write(f.worktree("upper", "web").join(index), "no index").expect("a file");

    let result = f.plan(&["upper", "lower", "main"], None);

    assert!(matches!(result, Err(RestackError::Repo(_))), "{result:?}");
}
