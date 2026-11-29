//! The status snapshot and its exit code: fixture workspaces cloned from fixture remotes, collected through the
//! host's git, asserting the rows, what is counted beside them, and that nothing is written.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use winter_workspace_core::{
    CheckoutRow, DashboardLayout, Diagnostics, EnvRow, Log, NoTrace, OrphanKind, OsFiles, PinPorts,
    Snapshot, StatusError, collect, exit_code, parse,
};
use winter_workspace_test_support::{
    CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot as tree_snapshot,
};

#[path = "support/programs.rs"]
mod programs;

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\
    base_port = 5000\nports_per_env = 10\n\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n\n\
    [[standalone_repository]]\nname = \"lib\"\n\n\
    [[standalone_repository]]\nname = \"tools\"\n";

/// A workspace of the projects `api` and `web`, each with a worktree in `alpha` and `beta`, and of the
/// standalones `lib` and `tools`, every one cloned from a remote of its own on `main`, with nothing to report.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

/// What one collection answered, and what it wrote to stderr.
struct Collected {
    outcome: Result<Snapshot, StatusError>,
    warnings: String,
}

impl Collected {
    #[track_caller]
    fn snapshot(&self) -> &Snapshot {
        match &self.outcome {
            Ok(snapshot) => snapshot,
            Err(error) => panic!("{error}: {}", self.warnings),
        }
    }

    #[track_caller]
    fn collection_error(&self) -> String {
        match &self.outcome {
            Err(StatusError::Collection(error)) => error.to_string(),
            other => panic!("not a collection error: {other:?}"),
        }
    }
}

impl Fixture {
    fn new() -> Self {
        Self::of(CONFIG)
    }

    fn of(config: &str) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let envs = ["alpha", "beta"];
        let root = WorkspaceBuilder::new(&tree)
            .config(config)
            .seeded_project("api", &envs)
            .seeded_project("web", &envs)
            .remote("lib", vec![commit("seed", "README")])
            .remote("tools", vec![commit("seed", "README")])
            .build()
            .expect("a workspace")
            .root;
        let fixture = Self { tree, root };
        for name in ["lib", "tools"] {
            fixture
                .git_support()
                .clone_remote(name, &fixture.root.join(name))
                .expect("a clone");
        }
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

    fn commit_locally(&self, repository: &str, file: &str) {
        self.git_support()
            .commit(&self.root.join(repository), &commit("local", file))
            .expect("a commit");
    }

    fn write(&self, relative: &str, content: &str) {
        fs::write(self.root.join(relative), content).expect("a file");
    }

    /// Stashes a change to the `README` of `repository`.
    fn stash(&self, repository: &str) {
        self.write(&format!("{repository}/README"), "stashed\n");
        self.git(repository, &["stash", "push", "--quiet"]);
    }

    /// Pushes the branch of the worktree `worktree` to `branch` of its remote, and has it track that.
    fn publish(&self, worktree: &str, branch: &str) {
        let refspec = format!("HEAD:{branch}");
        self.git(worktree, &["push", "--quiet", "-u", "origin", &refspec]);
    }

    /// Puts before the host's git a stand-in that notes the working directory and the arguments of each call,
    /// runs `first`, and then runs the host's.
    fn stand_in_git(&self, first: &str) {
        let stub = self.tree.root().join("bin/git");
        let calls = self.calls_file();
        let text = format!(
            "#!/bin/sh\nPATH=${{PATH#*:}}\nexport PATH\n\
             printf '%s|%s\\n' \"$(pwd)\" \"$*\" >>'{}'\n{first}\nexec git \"$@\"\n",
            calls.display()
        );
        fs::write(&stub, text).expect("a stand-in git");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("an executable");
    }

    fn calls_file(&self) -> PathBuf {
        self.tree.root().join("git-calls")
    }

    /// The directories below the root a `git status` was started in, sorted.
    fn status_calls(&self) -> Vec<String> {
        let root = fs::canonicalize(&self.root).expect("the root");
        let mut directories: Vec<String> = fs::read_to_string(self.calls_file())
            .expect("the calls")
            .lines()
            .filter_map(|line| {
                let (cwd, args) = line.split_once('|').expect("a call");
                let cwd = PathBuf::from(cwd);
                let below = cwd.strip_prefix(&root).unwrap_or(&cwd);
                args.starts_with("status ")
                    .then(|| below.display().to_string())
            })
            .collect();
        directories.sort();
        directories
    }

    fn collect_after(&self, spelled: &[&str], failed_refreshes: usize) -> Collected {
        let programs = programs::pinned(&self.tree);
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let patterns: Vec<_> = spelled
            .iter()
            .map(|pattern| parse(pattern).expect("a pattern"))
            .collect();
        let mut err = Vec::new();
        let outcome = collect(
            &ports,
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &self.root,
            &patterns,
            failed_refreshes,
        );
        Collected {
            outcome,
            warnings: String::from_utf8(err).expect("UTF-8"),
        }
    }

    fn collect(&self, spelled: &[&str]) -> Collected {
        self.collect_after(spelled, 0)
    }

    /// The exit code of a collection with no pattern, once it is known to answer 0 before `fault`.
    #[track_caller]
    fn faulted(&self, fault: impl FnOnce(&Self)) -> Collected {
        assert_eq!(exit_code(self.collect(&[]).snapshot(), false), 0);
        fault(self);
        self.collect(&[])
    }
}

fn commit(message: &str, file: &str) -> CommitSpec {
    CommitSpec {
        message: message.to_owned(),
        files: vec![(file.to_owned(), format!("{message}\n").into_bytes())],
        ..CommitSpec::default()
    }
}

/// The `<env>/<repo>` of every worktree row, in order.
fn rows(snapshot: &Snapshot) -> Vec<String> {
    snapshot
        .environments
        .iter()
        .flat_map(|env| {
            env.worktrees
                .iter()
                .map(move |worktree| format!("{}/{}", env.name, worktree.row.repo))
        })
        .collect()
}

fn standalone_names(snapshot: &Snapshot) -> Vec<&str> {
    snapshot
        .standalones
        .iter()
        .map(|row| row.repo.as_str())
        .collect()
}

fn environment<'s>(snapshot: &'s Snapshot, name: &str) -> &'s EnvRow {
    snapshot
        .environments
        .iter()
        .find(|env| env.name == name)
        .expect("an environment")
}

#[test]
fn a_workspace_gives_its_environments_checkouts_and_workspace_level() {
    // `tools` is pinned and, by the default, an extension; `lib` declares that it is none.
    let config = format!(
        "{}ref = \"main\"\n\n[[project_repository]]\nname = \"gone\"\n",
        CONFIG.replace("name = \"lib\"\n", "name = \"lib\"\nextension = false\n")
    );
    let fixture = Fixture::of(&config);
    // api: two commits no remote holds, one of them ahead of origin, and a stash.
    fixture.commit_locally("projects/api", "one.txt");
    fixture.git("projects/api", &["branch", "--quiet", "aside"]);
    fixture.stash("projects/api");
    // lib: ahead, behind, dirty, a local commit, and a stash.
    fixture
        .git_support()
        .push_to_remote("lib", &commit("elsewhere", "elsewhere.txt"))
        .expect("a commit");
    fixture.git("lib", &["fetch", "--quiet", "origin"]);
    fixture.commit_locally("lib", "mine.txt");
    fixture.stash("lib");
    fixture.write("lib/README", "changed\n");
    fixture.write("lib/new.txt", "new\n");
    fs::create_dir_all(fixture.root.join("projects/old")).expect("an undeclared directory");

    let collected = fixture.collect(&[]);
    let snapshot = collected.snapshot();

    assert_eq!(
        rows(snapshot),
        ["alpha/api", "alpha/web", "beta/api", "beta/web"]
    );
    let places: Vec<_> = snapshot
        .environments
        .iter()
        .map(|env| (env.name.as_str(), env.index, env.port_base))
        .collect();
    assert_eq!(places, [("alpha", 1, 5010), ("beta", 2, 5020)]);

    let checkout = |repo: &str| CheckoutRow {
        repo: repo.to_owned(),
        branch: Some("main".to_owned()),
        behind_origin: 0,
        ahead_origin: 0,
        dirty: 0,
        local_only_commits: 0,
        stashes: 0,
    };
    let projects: Vec<_> = snapshot
        .projects
        .iter()
        .map(|project| (project.checkout.clone(), project.drift.clone()))
        .collect();
    let absent = |repo: &str| CheckoutRow {
        branch: None,
        ..checkout(repo)
    };
    assert_eq!(
        projects,
        [
            (
                CheckoutRow {
                    ahead_origin: 1,
                    local_only_commits: 1,
                    stashes: 1,
                    ..checkout("api")
                },
                Vec::new()
            ),
            (absent("gone"), vec!["missing from projects/".to_owned()]),
            (absent("old"), vec!["undeclared in config".to_owned()]),
        ]
    );
    assert_eq!(
        snapshot.standalones,
        [
            CheckoutRow {
                behind_origin: 1,
                ahead_origin: 1,
                dirty: 2,
                local_only_commits: 1,
                stashes: 1,
                ..checkout("lib")
            },
            checkout("tools"),
        ]
    );

    let workspace = &snapshot.workspace;
    assert_eq!(workspace.root_path, fixture.root);
    assert_eq!(workspace.extensions, ["tools"]);
    let orphans: Vec<_> = workspace
        .orphans
        .iter()
        .map(|orphan| (orphan.kind, orphan.path.clone()))
        .collect();
    assert_eq!(
        orphans,
        [(OrphanKind::ProjectClone, fixture.root.join("projects/old"))]
    );
    assert_eq!(workspace.drift_missing, ["gone"]);
    assert_eq!(workspace.drift_undeclared, ["old"]);
    let [pin] = workspace.standalone_pins.as_slice() else {
        panic!("one pin: {:?}", workspace.standalone_pins);
    };
    assert_eq!(
        (pin.name.as_str(), pin.r#ref.as_str(), pin.kind),
        ("tools", "main", None)
    );
    assert_eq!(
        pin.head_commit.as_deref(),
        Some(fixture.git("tools", &["rev-parse", "HEAD"]).as_str())
    );
    // Three project entries outnumber two environments.
    assert_eq!(
        snapshot.dashboard,
        (DashboardLayout::Auto, DashboardLayout::ReposAsRows)
    );
}

#[test]
fn patterns_drop_the_environments_they_match_no_row_of_and_matching_nothing_is_an_error() {
    let fixture = Fixture::new();

    let beta = fixture.collect(&["beta/w*"]);
    let nothing = fixture.collect(&["alpha/none", "z*"]);

    assert_eq!(rows(beta.snapshot()), ["beta/web"]);
    assert_eq!(beta.snapshot().environments.len(), 1);
    assert_eq!(
        nothing.collection_error(),
        "no worktrees match: alpha/none, z*/*"
    );
}

#[test]
fn an_absent_matched_worktree_has_no_row_is_warned_and_exits_one() {
    let fixture = Fixture::new();

    let collected = fixture.faulted(|fixture| {
        fs::remove_dir_all(fixture.root.join("alpha/web")).expect("a removal");
    });
    let unmatched = fixture.collect(&["beta"]);

    let warning = "warning: alpha/web — missing on disk (run `winter ws init alpha`)\n";
    assert_eq!(collected.warnings, warning);
    let snapshot = collected.snapshot();
    assert_eq!(rows(snapshot), ["alpha/api", "beta/api", "beta/web"]);
    assert_eq!(snapshot.unseen.missing_worktrees, 1);
    assert_eq!(exit_code(snapshot, false), 1);
    assert_eq!(exit_code(snapshot, true), 1);

    assert_eq!(unmatched.warnings, warning);
    assert_eq!(unmatched.snapshot().unseen.missing_worktrees, 0);
    assert_eq!(exit_code(unmatched.snapshot(), true), 0);
}

#[test]
fn a_standalone_that_cannot_be_read_is_a_warning_and_no_row() {
    let fixture = Fixture::new();

    let collected = fixture.faulted(|fixture| {
        fixture.git("lib", &["config", "branch.main.merge", "refs/heads/gone"]);
    });

    let snapshot = collected.snapshot();
    assert_eq!(standalone_names(snapshot), ["tools"]);
    assert_eq!(snapshot.unseen.failed_standalones, 1);
    assert!(
        collected
            .warnings
            .starts_with("could not read the standalone lib: tracking ahead/behind probe failed"),
        "{}",
        collected.warnings
    );
    assert_eq!(exit_code(snapshot, false), 1);
    assert_eq!(exit_code(snapshot, true), 0);
}

#[test]
fn an_absent_standalone_has_no_row_is_warned_and_exits_one_without_patterns() {
    let fixture = Fixture::new();

    let collected = fixture.faulted(|fixture| {
        fs::remove_dir_all(fixture.root.join("lib")).expect("a removal");
    });

    let snapshot = collected.snapshot();
    assert_eq!(standalone_names(snapshot), ["tools"]);
    assert_eq!(snapshot.unseen.missing_standalones, 1);
    assert_eq!(
        collected.warnings,
        "warning: standalone/lib — missing on disk (run `winter ws init`)\n"
    );
    assert_eq!(exit_code(snapshot, false), 1);
    assert_eq!(exit_code(snapshot, true), 0);
}

#[test]
fn a_failed_worktree_probe_ends_the_collection_after_the_other_probes_of_its_environment() {
    let fixture = Fixture::new();
    fixture.stand_in_git(
        "case \"$1 $(pwd)\" in status\\ */alpha/api) echo broken >&2; exit 128;; esac",
    );

    let collected = fixture.collect(&[]);

    assert_eq!(collected.collection_error(), "status probe failed for api");
    assert_eq!(fixture.status_calls(), ["alpha/api", "alpha/web"]);
}

#[test]
fn each_row_keeps_its_upstream_and_the_first_unpinned_one_names_the_feature_branch() {
    let fixture = Fixture::new();
    fixture.publish("alpha/api", "feature-one");
    fixture.publish("alpha/web", "feature-two");

    let collected = fixture.collect(&[]);
    let narrowed = fixture.collect(&["alpha/web"]);

    let alpha = environment(collected.snapshot(), "alpha");
    let upstreams: Vec<_> = alpha
        .worktrees
        .iter()
        .map(|worktree| worktree.row.upstream.as_deref())
        .collect();
    assert_eq!(
        upstreams,
        [Some("origin/feature-one"), Some("origin/feature-two")]
    );
    assert_eq!(alpha.feature_branch.as_deref(), Some("feature-one"));
    assert_eq!(
        environment(collected.snapshot(), "beta").feature_branch,
        None
    );
    // A worktree the patterns leave out still names the branch.
    let alpha = environment(narrowed.snapshot(), "alpha");
    assert_eq!(alpha.feature_branch.as_deref(), Some("feature-one"));
}

/// Every file below the workspace and the remotes, git's indexes aside.
fn files(fixture: &Fixture) -> BTreeMap<PathBuf, String> {
    tree_snapshot(fixture.tree.root())
        .into_iter()
        .filter(|(path, _)| path.file_name().is_none_or(|name| name != "index"))
        .map(|(path, found)| (path, format!("{found:?}")))
        .collect()
}

#[test]
fn collecting_leaves_every_file_and_ref_unchanged() {
    let fixture = Fixture::of(&format!("{CONFIG}ref = \"main\"\n"));
    fixture.publish("alpha/api", "feature");
    fixture.commit_locally("alpha/api", "one.txt");
    fixture.stash("projects/api");
    fixture.write("alpha/web/README", "changed\n");
    fixture.write("lib/new.txt", "new\n");
    let refs = |repository: &str| {
        (
            fixture.git(repository, &["for-each-ref"]),
            fixture.git(repository, &["rev-parse", "HEAD"]),
            fixture.git(repository, &["stash", "list"]),
        )
    };
    let repositories = [
        "projects/api",
        "projects/web",
        "alpha/api",
        "alpha/web",
        "beta/api",
        "beta/web",
        "lib",
        "tools",
    ];
    let before = (files(&fixture), repositories.map(refs));

    let collected = fixture.collect(&[]);

    assert_eq!(collected.snapshot().environments.len(), 2);
    assert!(before == (files(&fixture), repositories.map(refs)));
}

#[test]
fn a_failed_refresh_exits_one_and_changes_nothing_else() {
    let fixture = Fixture::new();

    let clean = fixture.collect(&[]);
    let failed = fixture.collect_after(&[], 1);
    let scoped = fixture.collect_after(&["alpha"], 1);

    assert_eq!(exit_code(clean.snapshot(), false), 0);
    assert_eq!(exit_code(failed.snapshot(), false), 1);
    assert_eq!(exit_code(scoped.snapshot(), true), 1);
    let mut without = failed.snapshot().clone();
    without.unseen = clean.snapshot().unseen;
    assert_eq!(&without, clean.snapshot());
}

#[test]
fn a_configuration_that_does_not_parse_is_a_configuration_error() {
    let fixture = Fixture::new();
    fixture.write(".winter/config.toml", "main_branch =\n");

    let collected = fixture.collect(&[]);

    assert!(
        matches!(collected.outcome, Err(StatusError::Config(_))),
        "{:?}",
        collected.outcome
    );
}
