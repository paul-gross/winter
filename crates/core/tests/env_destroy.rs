//! `destroy` against the host's git in fixture workspaces: what one teardown removes, what refuses it, what it
//! keeps, what is left to a re-run, and what its dry run reports.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use winter_workspace_core::{
    Action, Call, Diagnostics, Exit, Finished, InitEvent, Log, Options, OsFiles, OsPrograms,
    PinPorts, ProcessEnv, ReadFiles, RunEnd, RunPrograms, Termination, WriteFiles, load_workspace,
};
use winter_workspace_test_support::{
    CommitSpec, Found, Git, TempTree, WorkspaceBuilder, snapshot, snapshot_outside_git,
};

#[path = "support/spans.rs"]
mod spans;
use spans::Spans;

#[path = "support/programs.rs"]
mod programs;

#[path = "support/no_services.rs"]
mod no_services;
use no_services::destroy_without_services;

const PROJECTS: [&str; 2] = ["api", "web"];

const STATE: &str = "[env_index]\nalpha = 1\nbeta = 2\n";

const EXCLUDES: &str = "user-line\n\n# >>> winter-dir/alpha (managed by winter)\n/alpha/\n\
                        # <<< winter-dir/alpha\n\n# >>> winter-dir/beta (managed by winter)\n/beta/\n\
                        # <<< winter-dir/beta\n";

const STRIPPED: &str =
    "user-line\n\n# >>> winter-dir/beta (managed by winter)\n/beta/\n# <<< winter-dir/beta\n";

struct Fixture {
    tree: TempTree,
    root: PathBuf,
    env: ProcessEnv,
    programs: Box<dyn RunPrograms>,
}

/// A workspace that declares `api` and `web`, with the environment `alpha` holding a worktree of each, its
/// sibling `beta` holding the same, both recorded and excluded.
fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let mut config = String::new();
    let mut builder = WorkspaceBuilder::new(&tree)
        .state(STATE)
        .root_repository("");
    for name in PROJECTS {
        config.push_str(&format!(
            "[[project_repository]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n"
        ));
        let seed = CommitSpec {
            message: "seed".to_owned(),
            files: vec![("README".to_owned(), b"fixture\n".to_vec())],
            ..CommitSpec::default()
        };
        builder = builder.remote(name, vec![seed]).project(name);
    }
    for env in ["alpha", "beta"] {
        for name in PROJECTS {
            builder = builder.env_worktree(env, name);
        }
    }
    let root = builder.config(&config).build().expect("a workspace").root;
    fs::create_dir_all(root.join(".git/info")).expect("info/");
    fs::write(root.join(".git/info/exclude"), EXCLUDES).expect("the exclude file");
    let env = ProcessEnv::from_vars(
        tree.env()
            .variables()
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let programs = Box::new(programs::pinned(&tree));
    Fixture {
        tree,
        root,
        env,
        programs,
    }
}

struct Ran {
    events: Vec<InitEvent>,
    end: RunEnd,
    stderr: String,
    spans: Vec<String>,
}

impl Fixture {
    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        Git::new(&self.tree)
            .expect("git")
            .run(cwd, args)
            .expect("git output")
            .trim()
            .to_owned()
    }

    fn exclude(&self) -> String {
        fs::read_to_string(self.path(".git/info/exclude")).expect("the exclude file")
    }

    fn state(&self) -> String {
        fs::read_to_string(self.path(".winter/state.toml")).expect("the state file")
    }

    fn recorded(&self) -> bool {
        self.state().contains("alpha")
    }

    fn destroy(&self, force: bool) -> Ran {
        self.destroy_with(force, &OsFiles, &OsFiles, &mut |_| Ok(()))
    }

    fn preview(&self, force: bool) -> Ran {
        let options = Options {
            force,
            dry_run: true,
            strict: false,
            provision_teardown: true,
        };
        self.run(options, &OsFiles, &ReadOnly, &mut |_| Ok(()))
    }

    /// Tears down `alpha` through the file ports given; `on` sees each event as the sink gets it.
    fn destroy_with(
        &self,
        force: bool,
        files: &dyn ReadFiles,
        writer: &dyn WriteFiles,
        on: &mut dyn FnMut(&InitEvent) -> Result<(), Termination>,
    ) -> Ran {
        let options = Options {
            force,
            dry_run: false,
            strict: false,
            provision_teardown: true,
        };
        self.run(options, files, writer, on)
    }

    fn run(
        &self,
        options: Options,
        files: &dyn ReadFiles,
        writer: &dyn WriteFiles,
        on: &mut dyn FnMut(&InitEvent) -> Result<(), Termination>,
    ) -> Ran {
        let workspace = load_workspace(&OsFiles, &self.root).expect("a configuration");
        let spans = Spans::default();
        let ports = PinPorts {
            files,
            writer,
            programs: &*self.programs,
            tracer: &spans,
        };
        let mut stderr = Vec::new();
        let mut events = Vec::new();
        let end = {
            let mut diagnostics = Diagnostics {
                err: &mut stderr,
                log: Log::DEFAULT,
            };
            destroy_without_services(
                &ports,
                &self.env,
                &mut diagnostics,
                &workspace,
                "alpha",
                options,
                &mut |event, _| {
                    events.push(event.clone());
                    on(event)
                },
            )
        };
        let spans = spans
            .0
            .into_inner()
            .expect("the spans")
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        Ran {
            events,
            end,
            stderr: String::from_utf8(stderr).expect("text"),
            spans,
        }
    }

    fn action(&self, repo: &str, relative: &str, action: Action, detail: &str) -> InitEvent {
        InitEvent::RepoAction {
            repo: repo.to_owned(),
            location: self.path(relative).display().to_string(),
            action,
            detail: detail.to_owned(),
        }
    }

    fn would_remove(&self, project: &str) -> InitEvent {
        let relative = format!("alpha/{project}");
        self.action(project, &relative, Action::WouldRemoveWorktree, "")
    }

    /// `rest`, behind the events of a provision teardown of `alpha` that finds no handler.
    fn after_provision(&self, rest: Vec<InitEvent>) -> Vec<InitEvent> {
        let mut events = vec![self.action(
            "alpha",
            "alpha",
            Action::ProvisionTeardownStarted,
            "data → resource",
        )];
        for stage in ["data", "resource"] {
            for action in [
                Action::ProvisionSubtargetStarted,
                Action::ProvisionNoHandlers,
            ] {
                events.push(self.stage(action, stage));
            }
        }
        events.push(self.action("alpha", "alpha", Action::ProvisionTeardownFinished, "ok"));
        events.extend(rest);
        events
    }

    fn stage(&self, action: Action, stage: &str) -> InitEvent {
        InitEvent::RepoAction {
            repo: "alpha".to_owned(),
            location: stage.to_owned(),
            action,
            detail: String::new(),
        }
    }

    fn would_strip(&self) -> InitEvent {
        self.action(
            "alpha",
            ".git/info/exclude",
            Action::WouldRemoveWorkspaceExclude,
            "/alpha/",
        )
    }

    /// Every file of the workspace outside git's own, the exclude file, the state, and what each source
    /// checkout holds of worktrees and branches.
    fn everything(&self) -> ((BTreeMap<PathBuf, Found>, String, String), Vec<String>) {
        let sources = PROJECTS
            .iter()
            .flat_map(|name| {
                let source = self.path("projects").join(name);
                [
                    self.git(&source, &["worktree", "list", "--porcelain"]),
                    self.git(&source, &["for-each-ref"]),
                ]
            })
            .collect();
        (self.untouched(), sources)
    }

    fn removed(&self, project: &str) -> InitEvent {
        let relative = format!("alpha/{project}");
        self.action(project, &relative, Action::WorktreeRemoved, "")
    }

    fn stripped(&self) -> InitEvent {
        self.action(
            "alpha",
            ".git/info/exclude",
            Action::WorkspaceExcludesUpdated,
            "removed /alpha/",
        )
    }

    /// What a refusal must leave as it was: the environment, its sibling, the exclude file, and the state.
    fn untouched(&self) -> (BTreeMap<PathBuf, Found>, String, String) {
        // Git refreshes an index when it is asked for a status.
        let found = snapshot_outside_git(&self.root);
        (found, self.exclude(), self.state())
    }
}

fn target(success: bool, between: Vec<InitEvent>) -> Vec<InitEvent> {
    let mut events = vec![InitEvent::TargetStarted {
        target: "alpha".to_owned(),
    }];
    events.extend(between);
    events.push(InitEvent::TargetCompleted {
        target: "alpha".to_owned(),
        success,
    });
    events
}

fn error(repo: &str, error: impl Into<String>) -> InitEvent {
    InitEvent::RepoError {
        repo: repo.to_owned(),
        error: error.into(),
    }
}

fn errors(ran: &Ran) -> Vec<(&str, &str)> {
    ran.events
        .iter()
        .filter_map(|event| match event {
            InitEvent::RepoError { repo, error } => Some((repo.as_str(), error.as_str())),
            _ => None,
        })
        .collect()
}

fn assert_ended(ran: &Ran, expected: bool) {
    assert!(
        matches!(ran.end, RunEnd::Completed { success } if success == expected),
        "{:?}: {:?}",
        ran.end,
        ran.events
    );
    assert_eq!(
        ran.events.last(),
        Some(&InitEvent::TargetCompleted {
            target: "alpha".to_owned(),
            success: expected,
        })
    );
}

#[test]
fn a_clean_environment_is_removed_with_its_block_and_index_and_nothing_else() {
    let f = fixture();
    let others = || ["beta", "projects"].map(|directory| snapshot_outside_git(&f.path(directory)));
    let before = others();

    let ran = f.destroy(false);

    assert_ended(&ran, true);
    assert_eq!(
        ran.events,
        target(
            true,
            f.after_provision(vec![
                f.removed("api"),
                f.removed("web"),
                f.action("alpha", "alpha", Action::EnvRemoved, ""),
                f.stripped(),
            ])
        )
    );
    assert_eq!(ran.stderr, "");
    assert_eq!(
        ran.spans
            .iter()
            .filter(|name| *name == "git worktree remove")
            .count(),
        2
    );
    assert!(!f.path("alpha").exists());
    assert_eq!(f.exclude(), STRIPPED);
    assert!(!f.recorded(), "{}", f.state());
    assert!(f.state().contains("beta = 2"));
    for name in PROJECTS {
        let source = f.path("projects").join(name);
        assert!(
            !f.git(&source, &["rev-parse", "refs/heads/alpha"])
                .is_empty()
        );
        let listed = f.git(&source, &["worktree", "list", "--porcelain"]);
        assert!(!listed.contains("/alpha/"), "{listed}");
    }
    assert_eq!(others(), before);
}

#[test]
fn a_dirty_worktree_refuses_the_target_unless_forced() {
    let f = fixture();
    for name in PROJECTS {
        fs::write(f.path("alpha").join(name).join("untracked"), "work\n").expect("a change");
    }
    let before = f.untouched();

    let ran = f.destroy(false);

    assert_ended(&ran, false);
    assert_eq!(
        ran.events,
        target(
            false,
            vec![error(
                "alpha",
                "refusing to destroy — dirty worktrees: api, web. Re-run with --force to bypass."
            )]
        )
    );
    assert_eq!(f.untouched(), before);

    let forced = f.destroy(true);

    assert_ended(&forced, true);
    assert!(!f.path("alpha").exists());
}

#[test]
fn a_worktree_whose_status_cannot_be_read_is_dirty() {
    let f = fixture();
    fs::write(f.path("projects/api/.git/worktrees/api/index"), "garbage").expect("an index");

    let ran = f.destroy(false);

    assert_ended(&ran, false);
    assert_eq!(
        errors(&ran),
        [(
            "alpha",
            "refusing to destroy — dirty worktrees: api. Re-run with --force to bypass."
        )]
    );
    assert!(f.path("alpha/api").is_dir() && f.path("alpha/web").is_dir());
    assert!(f.recorded());
}

#[test]
fn what_winter_did_not_create_is_kept_and_named_with_and_without_force() {
    for force in [false, true] {
        let f = fixture();
        // A clone where the declared `web` would be, a file, and a worktree of a project no longer declared.
        let git = Git::new(&f.tree).expect("git");
        f.git(
            &f.path("projects/web"),
            &[
                "worktree",
                "remove",
                &f.path("alpha/web").display().to_string(),
            ],
        );
        git.clone_remote("web", &f.path("alpha/web"))
            .expect("a clone");
        fs::write(f.path("alpha/notes"), "mine\n").expect("a file");
        git.bare_remote(
            "old",
            "main",
            &[CommitSpec {
                message: "seed".to_owned(),
                ..CommitSpec::default()
            }],
        )
        .expect("a remote");
        git.clone_remote("old", &f.path("projects/old"))
            .expect("a source");
        git.add_worktree(
            &f.path("projects/old"),
            &f.path("alpha/old"),
            "alpha",
            "origin/main",
        )
        .expect("a worktree");

        let ran = f.destroy(force);

        assert_ended(&ran, true);
        assert_eq!(
            ran.events,
            target(
                true,
                f.after_provision(vec![
                    f.removed("api"),
                    f.action("alpha", "alpha", Action::EnvKept, "notes, old, web"),
                    f.stripped(),
                ])
            ),
            "force {force}"
        );
        assert_eq!(
            ran.stderr,
            format!(
                "warning: {} is not a worktree of {}: kept\n",
                f.path("alpha/web").display(),
                f.path("projects/web").display()
            )
        );
        assert!(f.path("alpha/notes").is_file());
        assert!(f.path("alpha/web/.git").is_dir());
        assert!(f.path("alpha/old/.git").is_file());
        assert!(!f.recorded());
    }
}

#[test]
fn a_declared_project_with_nothing_at_its_location_is_warned_of_and_skipped() {
    let f = fixture();
    f.git(
        &f.path("projects/web"),
        &[
            "worktree",
            "remove",
            &f.path("alpha/web").display().to_string(),
        ],
    );

    let ran = f.destroy(false);

    assert_ended(&ran, true);
    assert_eq!(
        ran.stderr,
        format!(
            "warning: {} — missing on disk\n",
            f.path("alpha/web").display()
        )
    );
    assert!(!f.path("alpha").exists());
}

#[test]
fn a_location_whose_source_checkout_is_gone_is_kept() {
    let f = fixture();
    fs::remove_dir_all(f.path("projects/web")).expect("the source");

    let ran = f.destroy(true);

    assert_ended(&ran, true);
    assert!(
        ran.events
            .contains(&f.action("alpha", "alpha", Action::EnvKept, "web"))
    );
    assert!(f.path("alpha/web/README").is_file());
}

#[test]
fn a_failed_removal_keeps_the_directory_the_block_and_the_index_for_a_rerun() {
    let f = fixture();
    let location = f.path("alpha/api").display().to_string();
    f.git(&f.path("projects/api"), &["worktree", "lock", &location]);

    let ran = f.destroy(true);

    assert_ended(&ran, false);
    let failed = errors(&ran);
    assert_eq!(failed.len(), 2, "{failed:?}");
    assert_eq!(failed[0].0, "api");
    assert!(
        failed[0].1.starts_with("worktree removal failed for api"),
        "{failed:?}"
    );
    assert_eq!(
        failed[1],
        (
            "alpha",
            format!(
                "keeping {} and its index: api could not be removed",
                f.path("alpha").display()
            )
            .as_str()
        )
    );
    // The other worktrees are still attempted.
    assert!(ran.events.contains(&f.removed("web")));
    assert!(f.path("alpha/api/README").is_file());
    assert_eq!(f.exclude(), EXCLUDES);
    assert!(f.recorded());

    f.git(&f.path("projects/api"), &["worktree", "unlock", &location]);
    let again = f.destroy(false);

    assert_ended(&again, true);
    assert!(!f.path("alpha").exists());
    assert_eq!(f.exclude(), STRIPPED);
    assert!(!f.recorded());
}

#[test]
fn a_location_or_env_directory_swapped_for_a_link_after_the_inventory_is_not_removed() {
    for swapped in ["alpha/web", "alpha"] {
        let f = fixture();
        let before = snapshot(&f.path("beta"));
        let (from, to) = (f.path(swapped), f.path(&swapped.replace("alpha", "beta")));
        let removed = f.removed("api");

        let ran = f.destroy_with(false, &OsFiles, &OsFiles, &mut |event| {
            if *event == removed {
                fs::rename(&from, f.path("moved")).expect("set aside");
                symlink(&to, &from).expect("a link");
            }
            Ok(())
        });

        assert_ended(&ran, false);
        assert_eq!(
            errors(&ran)[0],
            (
                "web",
                format!(
                    "{} is not a worktree of the source checkout of web",
                    f.path("alpha/web").display()
                )
                .as_str()
            ),
            "{swapped}"
        );
        assert_eq!(snapshot(&f.path("beta")), before, "{swapped}");
        assert!(f.recorded());
    }
}

#[test]
fn an_env_directory_that_leads_out_of_the_root_refuses_the_target() {
    let f = fixture();
    let outside = f.tree.root().join("outside");
    fs::rename(f.path("alpha"), &outside).expect("moved out");
    symlink(&outside, f.path("alpha")).expect("a link");
    let before = snapshot(&outside);

    let ran = f.destroy(true);

    assert_ended(&ran, false);
    assert_eq!(
        errors(&ran),
        [(
            "alpha",
            format!(
                "refusing to clone alpha into {}: outside the workspace",
                f.path("alpha").display()
            )
            .as_str()
        )]
    );
    assert_eq!(snapshot(&outside), before);
    assert_eq!(f.exclude(), EXCLUDES);
    assert!(f.recorded());
}

#[test]
fn a_source_checkout_that_cannot_be_asked_fails_the_target_before_any_effect() {
    let f = fixture();
    let git_directory = f.path("projects/web/.git");
    fs::rename(&git_directory, f.path("moved.git")).expect("set aside");
    fs::write(&git_directory, "gitdir: /nonexistent\n").expect("a broken git file");
    let before = f.untouched();

    let ran = f.destroy(true);

    assert_ended(&ran, false);
    let failed = errors(&ran);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "web");
    assert_eq!(f.untouched(), before);
}

/// The host's files, but for the listing of one directory.
struct Unlistable(PathBuf);

impl ReadFiles for Unlistable {
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        OsFiles.read(path)
    }
    fn is_file(&self, path: &Path) -> bool {
        OsFiles.is_file(path)
    }
    fn exists(&self, path: &Path) -> bool {
        OsFiles.exists(path)
    }
    fn missing(&self, path: &Path) -> bool {
        OsFiles.missing(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        OsFiles.is_dir(path)
    }
    fn is_executable(&self, path: &Path) -> bool {
        OsFiles.is_executable(path)
    }
    fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
        if path == self.0 {
            return Err(io::Error::other("no listing"));
        }
        OsFiles.entries(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        OsFiles.read_link(path)
    }
}

#[test]
fn an_env_directory_that_cannot_be_listed_fails_the_target_before_any_effect() {
    let f = fixture();
    let before = f.untouched();

    let ran = f.destroy_with(
        true,
        &Unlistable(f.path("alpha")),
        &OsFiles,
        &mut |_| Ok(()),
    );

    assert_ended(&ran, false);
    assert_eq!(
        errors(&ran),
        [(
            "alpha",
            format!(
                "cannot list the env directory {}: no listing",
                f.path("alpha").display()
            )
            .as_str()
        )]
    );
    assert_eq!(f.untouched(), before);
}

#[test]
fn a_missing_env_directory_releases_what_is_recorded_of_it() {
    let f = fixture();
    fs::remove_dir_all(f.path("alpha")).expect("the environment");

    let ran = f.destroy(false);

    assert_ended(&ran, true);
    assert_eq!(
        ran.events,
        target(
            true,
            vec![
                f.stripped(),
                f.action("alpha", "alpha", Action::EnvMissing, "index 1 released"),
            ]
        )
    );
    assert_eq!(f.exclude(), STRIPPED);
    assert!(!f.recorded());

    let again = f.destroy(false);

    assert_ended(&again, false);
    assert_eq!(
        errors(&again),
        [(
            "alpha",
            format!("env directory not found at {}", f.path("alpha").display()).as_str()
        )]
    );
}

#[test]
fn a_registry_that_cannot_be_read_fails_a_missing_environment_before_any_effect() {
    let f = fixture();
    fs::remove_dir_all(f.path("alpha")).expect("the environment");
    fs::write(f.path(".winter/state.toml"), "[").expect("a broken state file");

    let ran = f.destroy(false);

    assert_ended(&ran, false);
    let failed = errors(&ran);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].1.contains("state.toml"), "{failed:?}");
    assert_eq!(f.exclude(), EXCLUDES);
}

#[test]
fn an_exclude_file_that_cannot_be_edited_fails_the_target_and_the_index_is_still_released() {
    let f = fixture();
    let file = f.path(".git/info/exclude");
    fs::write(&file, [0xff, b'\n']).expect("bytes that are no text");

    let ran = f.destroy(false);

    assert_ended(&ran, false);
    let path = file.display();
    assert_eq!(
        errors(&ran),
        [(
            "alpha",
            format!("{path} — the exclude file {path} is not UTF-8").as_str()
        )]
    );
    assert_eq!(fs::read(&file).expect("kept"), [0xff, b'\n']);
    assert!(!f.recorded());
}

#[test]
fn a_state_file_that_cannot_be_edited_fails_the_target_after_the_removals() {
    let f = fixture();
    fs::write(f.path(".winter/state.toml"), "[").expect("a broken state file");

    let ran = f.destroy(false);

    assert_ended(&ran, false);
    // The unreadable registry fails the provision teardown of each stage, and the teardown goes on.
    let failed = errors(&ran);
    assert_eq!(failed.len(), 3, "{failed:?}");
    assert!(
        failed[0]
            .1
            .starts_with("provision teardown of data: config error:")
    );
    assert!(
        failed[1]
            .1
            .starts_with("provision teardown of resource: config error:")
    );
    assert!(failed[2].1.contains("state.toml"), "{failed:?}");
    assert!(!f.path("alpha").exists());
    assert_eq!(f.exclude(), STRIPPED);
}

/// The host's files, but for the removal of an empty directory.
struct Stuck;

impl WriteFiles for Stuck {
    fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
        unreachable!()
    }
    fn writable_mode(&self, _: &Path) -> io::Result<u32> {
        unreachable!()
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        OsFiles.create_dir_all(path)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        OsFiles.remove(path)
    }
    fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
        Err(io::Error::other("it stays"))
    }
    fn update<'e>(
        &self,
        path: &Path,
        edit: &mut (dyn FnMut(Option<&[u8]>) -> Option<Vec<u8>> + 'e),
    ) -> io::Result<bool> {
        OsFiles.update(path, edit)
    }
}

#[test]
fn a_directory_that_cannot_be_removed_fails_the_target_and_the_later_steps_run() {
    let f = fixture();

    let ran = f.destroy_with(false, &OsFiles, &Stuck, &mut |_| Ok(()));

    assert_ended(&ran, false);
    assert_eq!(
        errors(&ran),
        [("alpha", "removing env directory — it stays")]
    );
    assert!(f.path("alpha").is_dir());
    assert_eq!(f.exclude(), STRIPPED);
    assert!(!f.recorded());
}

#[test]
fn a_sink_that_cannot_write_stops_the_teardown_with_its_ending() {
    let f = fixture();
    let removed = f.removed("api");

    let ran = f.destroy_with(false, &OsFiles, &OsFiles, &mut |event| {
        if *event == removed {
            return Err(Termination::BrokenPipe);
        }
        Ok(())
    });

    assert!(
        matches!(ran.end, RunEnd::Stopped(Termination::BrokenPipe)),
        "{:?}",
        ran.end
    );
    assert_eq!(ran.events.last(), Some(&removed));
    assert!(f.path("alpha/web").is_dir());
    assert!(f.recorded());
}

#[test]
fn inherited_variables_that_locate_a_repository_answer_for_no_worktree() {
    let mut f = fixture();
    let other = f.path(".git").into_os_string();
    let located = ["GIT_DIR", "GIT_COMMON_DIR"].map(|name| (OsString::from(name), other.clone()));
    let env = ProcessEnv::from_vars(
        f.tree
            .env()
            .variables()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .chain(located),
    );
    f.programs = Box::new(OsPrograms::new(&env, false));

    let ran = f.destroy(false);

    assert_ended(&ran, true);
    assert!(ran.events.contains(&f.removed("api")), "{:?}", ran.events);
    assert!(ran.events.contains(&f.stripped()), "{:?}", ran.events);
    assert!(!f.path("alpha").exists());
}

#[test]
fn a_directory_that_the_source_checkout_does_not_register_is_kept() {
    let f = fixture();
    let location = f.path("alpha/web").display().to_string();
    f.git(&f.path("projects/web"), &["worktree", "remove", &location]);
    // A copy of the sibling's worktree: it shares the repository, which registers no worktree here.
    fs::create_dir(f.path("alpha/web")).expect("a directory");
    for file in [".git", "README"] {
        fs::copy(
            f.path("beta/web").join(file),
            f.path("alpha/web").join(file),
        )
        .expect("a copy");
    }

    let ran = f.destroy(true);

    assert_ended(&ran, true);
    assert!(
        ran.events
            .contains(&f.action("alpha", "alpha", Action::EnvKept, "web")),
        "{:?}",
        ran.events
    );
    assert!(f.path("alpha/web/README").is_file());
}

/// The programs of the host, but for a `git worktree list`, which fails.
struct Unregistered(OsPrograms);

impl RunPrograms for Unregistered {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        if call
            .args
            .starts_with(&["worktree".as_ref(), "list".as_ref()])
        {
            return Ok(Finished {
                exit: Exit::Code(128),
                stdout: Vec::new(),
                stderr: b"no list".to_vec(),
            });
        }
        self.0.run(call)
    }
}

#[test]
fn a_source_checkout_that_cannot_list_its_worktrees_fails_the_target_before_any_effect() {
    let mut f = fixture();
    f.programs = Box::new(Unregistered(programs::pinned(&f.tree)));
    let before = f.untouched();

    let ran = f.destroy(true);

    assert_ended(&ran, false);
    let failed = errors(&ran);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "api");
    assert!(failed[0].1.contains("no list"), "{failed:?}");
    assert_eq!(f.untouched(), before);
}

#[test]
fn a_workspace_without_an_exclude_file_gets_none() {
    for absent in [".git/info", ".git"] {
        let f = fixture();
        fs::remove_dir_all(f.path(absent)).expect("removed");

        let ran = f.destroy(false);

        assert_ended(&ran, true);
        assert_eq!(
            ran.events,
            target(
                true,
                f.after_provision(vec![
                    f.removed("api"),
                    f.removed("web"),
                    f.action("alpha", "alpha", Action::EnvRemoved, ""),
                ])
            ),
            "{absent}"
        );
        assert!(!f.path(absent).exists(), "{absent}");
        assert!(!f.recorded(), "{absent}");
    }
}

#[test]
fn an_exclude_file_without_the_block_is_not_written() {
    let f = fixture();
    let file = f.path(".git/info/exclude");
    fs::write(&file, STRIPPED).expect("the exclude file");
    let inode = fs::metadata(&file).expect("metadata").ino();

    let ran = f.destroy(false);

    assert_ended(&ran, true);
    assert!(!ran.events.contains(&f.stripped()), "{:?}", ran.events);
    assert_eq!(f.exclude(), STRIPPED);
    assert_eq!(fs::metadata(&file).expect("metadata").ino(), inode);
}

/// The host's files, but for the update of one file.
struct Unwritable(PathBuf);

impl WriteFiles for Unwritable {
    fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
        unreachable!()
    }
    fn writable_mode(&self, _: &Path) -> io::Result<u32> {
        unreachable!()
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        OsFiles.create_dir_all(path)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        OsFiles.remove(path)
    }
    fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
        OsFiles.remove_empty_dir(path)
    }
    fn update<'e>(
        &self,
        path: &Path,
        edit: &mut (dyn FnMut(Option<&[u8]>) -> Option<Vec<u8>> + 'e),
    ) -> io::Result<bool> {
        if path.ends_with(&self.0) {
            return Err(io::Error::other("read only"));
        }
        OsFiles.update(path, edit)
    }
}

#[test]
fn an_exclude_file_that_cannot_be_written_fails_the_target_and_the_index_is_still_released() {
    for missing in [false, true] {
        let f = fixture();
        if missing {
            fs::remove_dir_all(f.path("alpha")).expect("the environment");
        }
        let writer = Unwritable(PathBuf::from("info/exclude"));

        let ran = f.destroy_with(false, &OsFiles, &writer, &mut |_| Ok(()));

        assert_ended(&ran, false);
        assert_eq!(
            errors(&ran),
            [(
                "alpha",
                format!("{} — read only", f.path(".git/info/exclude").display()).as_str()
            )],
            "missing {missing}"
        );
        assert!(!f.recorded(), "missing {missing}");
        let reported = f.action("alpha", "alpha", Action::EnvMissing, "index 1 released");
        assert_eq!(ran.events.contains(&reported), missing);
    }
}

#[test]
fn a_missing_environment_whose_index_cannot_be_released_is_not_reported_released() {
    let f = fixture();
    fs::remove_dir_all(f.path("alpha")).expect("the environment");
    let writer = Unwritable(PathBuf::from(".winter/state.toml"));

    let ran = f.destroy_with(false, &OsFiles, &writer, &mut |_| Ok(()));

    assert_ended(&ran, false);
    let failed = errors(&ran);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].1.contains("state.toml"), "{failed:?}");
    assert!(
        !ran.events.iter().any(|event| matches!(
            event,
            InitEvent::RepoAction {
                action: Action::EnvMissing,
                ..
            }
        )),
        "{:?}",
        ran.events
    );
    assert!(f.recorded());
}

/// The host's files, but for every listing of one directory after the first.
struct ListedOnce(PathBuf, AtomicUsize);

impl ReadFiles for ListedOnce {
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        OsFiles.read(path)
    }
    fn is_file(&self, path: &Path) -> bool {
        OsFiles.is_file(path)
    }
    fn exists(&self, path: &Path) -> bool {
        OsFiles.exists(path)
    }
    fn missing(&self, path: &Path) -> bool {
        OsFiles.missing(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        OsFiles.is_dir(path)
    }
    fn is_executable(&self, path: &Path) -> bool {
        OsFiles.is_executable(path)
    }
    fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
        if path == self.0 && self.1.fetch_add(1, Ordering::SeqCst) > 0 {
            return Err(io::Error::other("no listing"));
        }
        OsFiles.entries(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        OsFiles.read_link(path)
    }
}

#[test]
fn a_directory_that_cannot_be_listed_after_the_removals_fails_the_target_and_the_later_steps_run() {
    let f = fixture();
    let files = ListedOnce(f.path("alpha"), AtomicUsize::new(0));

    let ran = f.destroy_with(false, &files, &OsFiles, &mut |_| Ok(()));

    assert_ended(&ran, false);
    assert_eq!(
        errors(&ran),
        [("alpha", "removing env directory — no listing")]
    );
    assert!(f.path("alpha").is_dir());
    assert_eq!(f.exclude(), STRIPPED);
    assert!(!f.recorded());
}

/// A file port that takes no write: a dry run asks for none.
struct ReadOnly;

impl WriteFiles for ReadOnly {
    fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
        unreachable!()
    }
    fn writable_mode(&self, _: &Path) -> io::Result<u32> {
        unreachable!()
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        panic!("a directory made at {}", path.display())
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        panic!("removed {}", path.display())
    }
    fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
        panic!("removed {}", path.display())
    }
    fn update<'e>(
        &self,
        path: &Path,
        _: &mut (dyn FnMut(Option<&[u8]>) -> Option<Vec<u8>> + 'e),
    ) -> io::Result<bool> {
        panic!("updated {}", path.display())
    }
}

/// The programs of the host, with the arguments of every call kept.
struct Recording(OsPrograms, Arc<Mutex<Vec<String>>>);

impl RunPrograms for Recording {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let args: Vec<_> = call.args.iter().map(|arg| arg.to_string_lossy()).collect();
        self.1.lock().expect("the calls").push(args.join(" "));
        self.0.run(call)
    }
}

#[test]
fn the_preview_of_a_clean_environment_lists_the_removals_and_changes_nothing() {
    let mut f = fixture();
    let calls = Arc::new(Mutex::new(Vec::new()));
    f.programs = Box::new(Recording(programs::pinned(&f.tree), Arc::clone(&calls)));
    let before = f.everything();

    let ran = f.preview(false);

    assert_ended(&ran, true);
    assert_eq!(
        ran.events,
        target(
            true,
            f.after_provision(vec![
                f.would_remove("api"),
                f.would_remove("web"),
                f.action("alpha", "alpha", Action::WouldRemoveEnv, ""),
                f.would_strip(),
            ])
        )
    );
    assert_eq!(ran.stderr, "");
    assert_eq!(f.everything(), before);
    let calls = calls.lock().expect("the calls");
    assert!(
        calls.iter().any(|call| call.starts_with("worktree list")),
        "{calls:?}"
    );
    for call in calls.iter() {
        assert!(
            !call.starts_with("worktree remove") && !call.starts_with("config"),
            "{calls:?}"
        );
    }
}

#[test]
fn the_preview_of_an_environment_with_a_stray_file_names_what_would_keep_it() {
    let f = fixture();
    fs::write(f.path("alpha/notes"), "mine\n").expect("a file");
    fs::create_dir(f.path("alpha/.cache")).expect("a directory");

    let ran = f.preview(false);

    assert_ended(&ran, true);
    assert_eq!(
        ran.events,
        target(
            true,
            f.after_provision(vec![
                f.would_remove("api"),
                f.would_remove("web"),
                f.action("alpha", "alpha", Action::WouldKeepEnv, ".cache, notes"),
                f.would_strip(),
            ])
        )
    );
}

#[test]
fn a_dirty_worktree_refuses_the_preview_unless_forced() {
    let f = fixture();
    fs::write(f.path("alpha/web/untracked"), "work\n").expect("a change");
    let before = f.everything();

    let ran = f.preview(false);

    assert_ended(&ran, false);
    assert_eq!(
        ran.events,
        target(
            false,
            vec![error(
                "alpha",
                "refusing to destroy — dirty worktrees: web. Re-run with --force to bypass."
            )]
        )
    );

    let forced = f.preview(true);

    assert_ended(&forced, true);
    assert!(forced.events.contains(&f.would_remove("web")));
    assert_eq!(f.everything(), before);
}

#[test]
fn the_preview_of_a_missing_env_directory_names_the_release_and_keeps_the_record() {
    let f = fixture();
    fs::remove_dir_all(f.path("alpha")).expect("the environment");
    let before = f.everything();

    let ran = f.preview(false);

    assert_ended(&ran, true);
    assert_eq!(
        ran.events,
        target(
            true,
            vec![f.action(
                "alpha",
                "alpha",
                Action::EnvMissing,
                "index 1 would be released"
            )]
        )
    );
    assert_eq!(f.everything(), before);
}

#[test]
fn an_exclude_file_that_cannot_be_located_fails_the_preview() {
    let f = fixture();
    fs::rename(f.path(".git"), f.path("moved.git")).expect("set aside");
    fs::write(f.path(".git"), "gitdir: /nonexistent\n").expect("a broken git file");

    let ran = f.preview(false);

    assert_ended(&ran, false);
    let failed = errors(&ran);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "alpha");
    assert!(
        failed[0].1.starts_with("workspace exclude — "),
        "{failed:?}"
    );
    assert!(ran.events.contains(&f.would_remove("api")));
}

#[test]
fn an_exclude_file_that_is_no_text_fails_the_preview_as_it_fails_the_teardown() {
    let f = fixture();
    let file = f.path(".git/info/exclude");
    fs::write(&file, [0xff, b'\n']).expect("bytes that are no text");

    let ran = f.preview(false);

    assert_ended(&ran, false);
    let path = file.display();
    assert_eq!(
        errors(&ran),
        [(
            "alpha",
            format!("{path} — the exclude file {path} is not UTF-8").as_str()
        )]
    );

    let torn_down = f.destroy(false);

    assert_ended(&torn_down, false);
    assert_eq!(errors(&torn_down), errors(&ran));
}

#[test]
fn the_preview_names_what_stands_at_a_project_location_and_is_no_worktree_as_kept() {
    let f = fixture();
    let location = f.path("alpha/web").display().to_string();
    f.git(&f.path("projects/web"), &["worktree", "remove", &location]);
    fs::create_dir(f.path("alpha/web")).expect("a directory");

    let ran = f.preview(false);

    assert_ended(&ran, true);
    assert_eq!(
        ran.events,
        target(
            true,
            f.after_provision(vec![
                f.would_remove("api"),
                f.action("alpha", "alpha", Action::WouldKeepEnv, "web"),
                f.would_strip(),
            ])
        )
    );
}

#[test]
fn the_preview_names_the_strip_of_a_block_without_its_end_marker() {
    let f = fixture();
    fs::write(
        f.path(".git/info/exclude"),
        "user-line\n# >>> winter-dir/alpha (managed by winter)\n/alpha/\n",
    )
    .expect("the exclude file");

    let ran = f.preview(false);

    assert_ended(&ran, true);
    assert!(ran.events.contains(&f.would_strip()), "{:?}", ran.events);

    let torn_down = f.destroy(false);

    assert_ended(&torn_down, true);
    assert!(
        torn_down.events.contains(&f.stripped()),
        "{:?}",
        torn_down.events
    );
}

#[test]
fn a_preview_names_no_strip_where_there_is_no_block() {
    for absent in [".git/info/exclude", ".git", "the block"] {
        let f = fixture();
        match absent {
            ".git" => fs::remove_dir_all(f.path(absent)).expect("removed"),
            "the block" => {
                fs::write(f.path(".git/info/exclude"), STRIPPED).expect("the exclude file");
            }
            _ => fs::remove_file(f.path(absent)).expect("removed"),
        }

        let ran = f.preview(false);

        assert_ended(&ran, true);
        assert_eq!(
            ran.events,
            target(
                true,
                f.after_provision(vec![
                    f.would_remove("api"),
                    f.would_remove("web"),
                    f.action("alpha", "alpha", Action::WouldRemoveEnv, ""),
                ])
            ),
            "{absent}"
        );
    }
}

#[test]
fn an_env_directory_that_cannot_be_listed_for_the_leftovers_fails_the_preview() {
    let f = fixture();
    let files = ListedOnce(f.path("alpha"), AtomicUsize::new(0));
    let options = Options {
        force: false,
        dry_run: true,
        strict: false,
        provision_teardown: true,
    };

    let ran = f.run(options, &files, &ReadOnly, &mut |_| Ok(()));

    assert_ended(&ran, false);
    assert_eq!(
        errors(&ran),
        [(
            "alpha",
            format!(
                "cannot list the env directory {}: no listing",
                f.path("alpha").display()
            )
            .as_str()
        )]
    );
    assert!(ran.events.contains(&f.would_strip()), "{:?}", ran.events);
}
