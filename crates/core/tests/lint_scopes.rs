//! `winter lint`'s scope resolution and its `--changed` file set, over fixture workspaces and the host's git.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    Diagnostics, Level, LintError, LintRequest, LintResolution, LintScope, LintScopeError,
    LintScopeKind, Log, NoTrace, OsFiles, PinPorts, Resolved, Workspace, load_workspace,
    resolve_lint_scopes,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/programs.rs"]
mod programs;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\n\n\
    [[project_repository]]\nname = \"web\"\n\n\
    [[standalone_repository]]\nname = \"tools\"\n";

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    workspace: Workspace,
}

impl Fixture {
    fn new(config: &str, build: impl FnOnce(WorkspaceBuilder<'_>) -> WorkspaceBuilder<'_>) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let root = build(WorkspaceBuilder::new(&tree).config(config))
            .build()
            .expect("a workspace")
            .root;
        let workspace = load_workspace(&OsFiles, &root).expect("a loaded workspace");
        Self {
            tree,
            root,
            workspace,
        }
    }

    /// Projects `api` then `web`, a standalone `tools`, and environments `alpha` and `beta` that each hold
    /// a worktree of both projects.
    fn standard() -> Self {
        Self::new(CONFIG, |builder| {
            builder
                .seeded_project("api", &["alpha", "beta"])
                .seeded_project("web", &["alpha", "beta"])
        })
    }

    /// What `request` resolves to from `invocation`, and what it wrote to stderr.
    fn resolve(
        &self,
        request: &LintRequest,
        invocation: &Path,
    ) -> (Result<LintResolution, LintError>, String) {
        let programs = programs::pinned(&self.tree);
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log {
                threshold: Level::Debug,
                switched: false,
            },
        };
        let resolved = resolve_lint_scopes(
            &ports,
            &mut diagnostics,
            &self.workspace,
            &self.root,
            invocation,
            request,
        );
        (resolved, String::from_utf8(err).expect("UTF-8"))
    }

    fn scopes(&self, names: &[&str], invocation: &Path) -> Vec<Resolved> {
        match self.resolve(&request(names, false, false), invocation).0 {
            Ok(LintResolution::Scopes(scopes)) => scopes,
            other => panic!("scopes expected: {other:?}"),
        }
    }

    fn refused(&self, names: &[&str]) -> LintScopeError {
        match self.resolve(&request(names, false, false), &self.root).0 {
            Err(LintError::Scope(error)) => error,
            other => panic!("a refusal expected: {other:?}"),
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}

fn request(names: &[&str], all: bool, changed: bool) -> LintRequest {
    LintRequest {
        names: names.iter().map(|name| (*name).to_owned()).collect(),
        all,
        changed,
    }
}

/// The kind, label, and paths below `root` of each scope.
fn shown(root: &Path, scopes: &[Resolved]) -> Vec<(LintScopeKind, String, Vec<String>)> {
    scopes
        .iter()
        .map(|resolved| {
            let LintScope { kind, paths } = &resolved.scope;
            let below = paths
                .iter()
                .map(|path| {
                    path.strip_prefix(root)
                        .expect("under root")
                        .display()
                        .to_string()
                })
                .collect();
            (*kind, resolved.label.clone(), below)
        })
        .collect()
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn all_envs() -> (LintScopeKind, String, Vec<String>) {
    (
        LintScopeKind::All,
        "all envs".to_owned(),
        strings(&["alpha/api", "alpha/web", "beta/api", "beta/web"]),
    )
}

#[test]
fn no_name_inside_an_environment_is_that_environment() {
    let fixture = Fixture::standard();
    let inside = fixture.path("alpha/api/docs");
    fs::create_dir_all(&inside).expect("a directory");

    let scopes = fixture.scopes(&[], &inside);

    assert_eq!(
        shown(&fixture.root, &scopes),
        [(
            LintScopeKind::Env,
            "env: alpha".to_owned(),
            strings(&["alpha/api", "alpha/web"])
        )]
    );
}

#[test]
fn no_name_elsewhere_and_all_are_every_environment() {
    let fixture = Fixture::standard();
    let outside = fixture.tree.root().join("elsewhere");
    fs::create_dir_all(&outside).expect("a directory");

    for invocation in [fixture.root.clone(), fixture.path("projects/api"), outside] {
        let scopes = fixture.scopes(&[], &invocation);
        assert_eq!(
            shown(&fixture.root, &scopes),
            [all_envs()],
            "{invocation:?}"
        );
    }
    let (all, _) = fixture.resolve(&request(&[], true, false), &fixture.path("alpha/api"));
    let Ok(LintResolution::Scopes(scopes)) = all else {
        panic!("scopes expected: {all:?}");
    };
    assert_eq!(shown(&fixture.root, &scopes), [all_envs()]);
}

#[test]
fn names_resolve_in_bytewise_order_to_repositories_and_environments() {
    let fixture = Fixture::standard();

    let scopes = fixture.scopes(&["web", "api", "beta"], &fixture.root);

    assert_eq!(
        shown(&fixture.root, &scopes),
        [
            (
                LintScopeKind::Repo,
                "repo: api".to_owned(),
                strings(&["projects/api"])
            ),
            (
                LintScopeKind::Env,
                "env: beta".to_owned(),
                strings(&["beta/api", "beta/web"])
            ),
            (
                LintScopeKind::Repo,
                "repo: web".to_owned(),
                strings(&["projects/web"])
            ),
        ]
    );
}

#[test]
fn a_glob_matches_environments_and_projects() {
    let fixture = Fixture::standard();

    let scopes = fixture.scopes(&["a*"], &fixture.root);
    let labels: Vec<_> = scopes
        .iter()
        .map(|resolved| resolved.label.as_str())
        .collect();
    assert_eq!(labels, ["env: alpha", "repo: api"]);

    let (none, _) = fixture.resolve(&request(&["zz*"], false, false), &fixture.root);
    assert!(matches!(none, Ok(LintResolution::NoMatch)), "{none:?}");

    let scopes = fixture.scopes(&["zz*", "api"], &fixture.root);
    let labels: Vec<_> = scopes
        .iter()
        .map(|resolved| resolved.label.as_str())
        .collect();
    assert_eq!(labels, ["repo: api"]);
}

#[test]
fn a_standalone_the_workspace_and_a_stranger_are_unknown() {
    let fixture = Fixture::standard();

    for name in ["tools", "workspace", "ghost"] {
        assert!(
            matches!(fixture.refused(&[name]), LintScopeError::Unknown { name: ref got } if got == name),
            "{name}"
        );
    }
    assert!(matches!(
        fixture.refused(&["api", "ghost"]),
        LintScopeError::Unknown { name } if name == "ghost"
    ));
}

#[test]
fn a_name_that_is_a_project_and_an_environment_is_ambiguous() {
    let fixture = Fixture::new(
        "main_branch = \"main\"\nenv_aliases = [\"api\"]\n\n\
         [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n",
        |builder| {
            builder
                .seeded_project("api", &[])
                .seeded_project("web", &["api"])
        },
    );

    let error = fixture.refused(&["api"]);

    assert!(
        matches!(error, LintScopeError::Ambiguous { .. }),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "`api` matches both a repo and an env — rename one to disambiguate"
    );
}

#[test]
fn a_repository_that_is_a_project_and_a_standalone_resolves_as_the_project() {
    let fixture = Fixture::new(
        "main_branch = \"main\"\nenv_aliases = [\"alpha\"]\n\n\
         [[project_repository]]\nname = \"api\"\n\n\
         [[standalone_repository]]\nname = \"api\"\npath = \"elsewhere\"\n",
        |builder| builder.seeded_project("api", &["alpha"]),
    );

    let scopes = fixture.scopes(&["api"], &fixture.root);

    assert_eq!(
        shown(&fixture.root, &scopes),
        [(
            LintScopeKind::Repo,
            "repo: api".to_owned(),
            strings(&["projects/api"])
        )]
    );
}

#[test]
fn a_combination_is_refused_before_git_starts() {
    let fixture = Fixture::standard();
    stand_in_git::record(&fixture.tree, "");

    let both = fixture
        .resolve(&request(&["api"], true, false), &fixture.root)
        .0;
    let all_three = fixture
        .resolve(&request(&["api"], true, true), &fixture.root)
        .0;

    for (refused, message) in [
        (both, "a scope name, --all are mutually exclusive"),
        (
            all_three,
            "a scope name, --all, --changed are mutually exclusive",
        ),
    ] {
        match refused {
            Err(LintError::Scope(error @ LintScopeError::Exclusive { .. })) => {
                assert_eq!(error.to_string(), message);
            }
            other => panic!("an exclusive refusal expected: {other:?}"),
        }
    }
    assert_eq!(stand_in_git::calls(&fixture.tree, &fixture.root), []);
}

#[test]
fn an_environment_directory_that_cannot_be_listed_is_an_internal_failure() {
    let fixture = Fixture::standard();
    let alpha = fixture.path("alpha");
    let mode = |mode| fs::set_permissions(&alpha, fs::Permissions::from_mode(mode));
    mode(0o000).expect("a mode");
    if fs::read_dir(&alpha).is_ok() {
        // This user may read any directory.
        mode(0o755).expect("the mode restored");
        return;
    }

    let (resolved, _) = fixture.resolve(&request(&[], true, false), &fixture.root);
    mode(0o755).expect("the mode restored");

    assert!(
        matches!(resolved, Err(LintError::Internal(_))),
        "{resolved:?}"
    );
}

/// A clone of `api` whose seed holds `old.md`, with its fixture tools.
struct Changed {
    fixture: Fixture,
    git: PathBuf,
}

impl Changed {
    fn new() -> Self {
        let seed = CommitSpec {
            message: "seed".to_owned(),
            files: vec![
                ("README".to_owned(), b"x\n".to_vec()),
                ("old.md".to_owned(), b"old\n".to_vec()),
            ],
            ..CommitSpec::default()
        };
        let fixture = Fixture::new(CONFIG, |builder| {
            builder.remote("api", vec![seed]).project("api")
        });
        let git = fs::canonicalize(fixture.path("projects/api")).expect("a top");
        Self { fixture, git }
    }

    fn git(&self, args: &[&str]) -> String {
        Git::new(&self.fixture.tree)
            .expect("git")
            .run(&self.git, args)
            .expect("a git call")
    }

    fn commit(&self, file: &str) {
        let spec = CommitSpec::adding(file);
        Git::new(&self.fixture.tree)
            .expect("git")
            .commit(&self.git, &spec)
            .expect("a commit");
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.git.join(relative);
        fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
        fs::write(path, content).expect("a file");
    }

    /// The scope `--changed` resolves to from `invocation`, and what it wrote to stderr.
    fn changed(&self, invocation: &Path) -> (Resolved, String) {
        let (resolved, err) = self.fixture.resolve(&request(&[], false, true), invocation);
        match resolved {
            Ok(LintResolution::Scopes(mut scopes)) if scopes.len() == 1 => (scopes.remove(0), err),
            other => panic!("one scope expected: {other:?}"),
        }
    }

    fn below(&self, resolved: &Resolved) -> Vec<String> {
        resolved
            .scope
            .paths
            .iter()
            .map(|path| {
                path.strip_prefix(&self.git)
                    .expect("under top")
                    .display()
                    .to_string()
            })
            .collect()
    }
}

#[test]
fn changed_holds_the_working_tree_and_the_unpushed_paths_once_each() {
    let changed = Changed::new();
    changed.commit("pushed.md");
    changed.write("staged.md", "staged\n");
    changed.git(&["add", "staged.md"]);
    changed.write("README", "edited\n");
    changed.write("untracked.md", "untracked\n");
    changed.write("notes/inner.md", "inner\n");
    changed.git(&["mv", "old.md", "moved.md"]);
    // Also edited after the commit that changed it, so it is in both sets.
    changed.write("pushed.md", "edited again\n");

    let (resolved, err) = changed.changed(&changed.git);

    assert_eq!(resolved.label, "changed (api)");
    assert_eq!(resolved.scope.kind, LintScopeKind::Changed);
    let paths = changed.below(&resolved);
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        [
            "README",
            "moved.md",
            "notes",
            "pushed.md",
            "staged.md",
            "untracked.md"
        ]
    );
    assert!(!paths.contains(&"old.md".to_owned()), "{paths:?}");
    assert_eq!(err, "");
}

#[test]
fn an_unpushed_path_comes_after_the_working_tree_paths() {
    let changed = Changed::new();
    changed.commit("pushed.md");
    changed.write("README", "edited\n");

    let (resolved, _) = changed.changed(&changed.git);

    assert_eq!(changed.below(&resolved), ["README", "pushed.md"]);
}

#[test]
fn a_clean_repository_level_with_its_upstream_has_no_path() {
    let changed = Changed::new();

    let (resolved, err) = changed.changed(&changed.git.join("."));

    assert_eq!(resolved.scope.paths, Vec::<PathBuf>::new());
    assert_eq!(err, "");
}

#[test]
fn without_an_upstream_the_unpushed_paths_are_those_of_the_main_branch() {
    let changed = Changed::new();
    changed.commit("pushed.md");
    changed.git(&["branch", "--unset-upstream"]);

    let (resolved, err) = changed.changed(&changed.git);

    assert_eq!(changed.below(&resolved), ["pushed.md"]);
    assert_eq!(err, "");
}

#[test]
fn with_neither_base_the_working_tree_alone_is_changed_and_nothing_is_written() {
    let changed = Changed::new();
    changed.commit("pushed.md");
    changed.git(&["remote", "remove", "origin"]);
    changed.write("untracked.md", "untracked\n");

    let (resolved, err) = changed.changed(&changed.git);

    assert_eq!(changed.below(&resolved), ["untracked.md"]);
    assert_eq!(err, "");
}

#[test]
fn outside_a_repository_the_refusal_names_the_directory_as_given() {
    let fixture = Fixture::standard();
    let elsewhere = fixture.tree.root().join("elsewhere");
    fs::create_dir_all(&elsewhere).expect("a directory");

    for invocation in [elsewhere, PathBuf::from("nowhere")] {
        let (resolved, _) = fixture.resolve(&request(&[], false, true), &invocation);
        match resolved {
            Err(LintError::Scope(error @ LintScopeError::NotInRepository { .. })) => assert_eq!(
                error.to_string(),
                format!(
                    "--changed must run inside a git repository (cwd: {})",
                    invocation.display()
                )
            ),
            other => panic!("a refusal expected: {other:?}"),
        }
    }
}
