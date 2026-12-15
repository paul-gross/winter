//! Installing and pruning the skill copies of the Copy harness, over a real tree.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use winter_workspace_core::{
    Action, Edit, InitEvent, InstallError, OsFiles, ReadFiles, SkillTarget, SourceSkill,
    install_skills as install,
};
use winter_workspace_core::{Vendor, WriteFiles};
use winter_workspace_test_support::TempTree;

const BODY: &str = "# Title\n";
const NAMED: &str = "---\nname: kit-a\n---\n\n# Title\n";

/// A tree with the workspace at `workspace/` and the source skill `a` under `ext/skills`.
fn tree() -> (TempTree, PathBuf, Vec<SourceSkill>) {
    let tree = TempTree::new().expect("a tree");
    let workspace = tree.workspace_dir();
    let src = source(&tree.root().join("ext/skills"), "x1");
    (tree, workspace, src)
}

/// The skill `a` under `root`, its asset holding `asset`.
fn source(root: &Path, asset: &str) -> Vec<SourceSkill> {
    let dir = root.join("a");
    fs::create_dir_all(dir.join("assets")).expect("a skill");
    fs::write(dir.join("SKILL.md"), BODY).expect("a file");
    fs::write(dir.join("assets/x.txt"), asset).expect("an asset");
    vec![SourceSkill {
        dir,
        installed: "kit-a".to_owned(),
    }]
}

fn skills(workspace: &Path) -> PathBuf {
    workspace.join(".opencode/skill")
}

/// What a pass reported, and how it ended.
struct Pass {
    events: Vec<(Action, String)>,
    result: Result<(), InstallError>,
}

fn run_with(workspace: &Path, src: Option<&[SourceSkill]>, writer: &dyn WriteFiles) -> Pass {
    let mut events = Vec::new();
    let mut emit = |event: InitEvent| {
        if let InitEvent::RepoAction {
            repo,
            location,
            action,
            detail,
        } = event
        {
            assert_eq!((repo.as_str(), detail.as_str()), ("ext", ""));
            events.push((action, location.rsplit('/').next().unwrap().to_owned()));
        }
        Ok(())
    };
    let at = SkillTarget {
        root: workspace,
        prefix: "kit",
        owner: "ext",
    };
    let result = install(
        &OsFiles,
        writer,
        Vendor::Opencode,
        src,
        &at,
        Some(&mut emit),
    )
    .expect("no termination");
    Pass { events, result }
}

fn run(workspace: &Path, src: Option<&[SourceSkill]>) -> Pass {
    run_with(workspace, src, &OsFiles)
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|read| {
            read.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn created() -> Vec<(Action, String)> {
    vec![(Action::SkillCreated, "kit-a".to_owned())]
}

fn updated() -> Vec<(Action, String)> {
    vec![(Action::SkillUpdated, "kit-a".to_owned())]
}

#[test]
fn a_first_run_copies_with_the_name_and_a_second_run_changes_nothing() {
    let (_tree, workspace, src) = tree();
    let first = run(&workspace, Some(&src));
    first.result.expect("installed");
    assert_eq!(first.events, created());
    let copy = skills(&workspace).join("kit-a");
    assert_eq!(fs::read_to_string(copy.join("SKILL.md")).unwrap(), NAMED);
    assert_eq!(fs::read_to_string(copy.join("assets/x.txt")).unwrap(), "x1");
    assert_eq!(
        fs::read_to_string(src[0].dir.join("SKILL.md")).unwrap(),
        BODY
    );
    assert_eq!(entries(&skills(&workspace)), ["kit-a"]);
    let marks = |p: &Path| {
        [
            copy.join("SKILL.md"),
            copy.join("assets"),
            copy.join("assets/x.txt"),
            p.to_path_buf(),
        ]
        .map(|path| fs::metadata(path).unwrap().mtime_nsec())
    };
    let before = marks(&copy);
    let second = run(&workspace, Some(&src));
    second.result.expect("installed");
    assert_eq!(second.events, []);
    assert_eq!(marks(&copy), before);
}

#[test]
fn a_changed_source_asset_replaces_the_copy_and_leaves_no_staging_entry() {
    let (_tree, workspace, src) = tree();
    run(&workspace, Some(&src)).result.unwrap();
    fs::write(src[0].dir.join("assets/x.txt"), "x2").unwrap();
    let pass = run(&workspace, Some(&src));
    pass.result.expect("installed");
    assert_eq!(pass.events, updated());
    assert_eq!(
        fs::read_to_string(skills(&workspace).join("kit-a/assets/x.txt")).unwrap(),
        "x2"
    );
    assert_eq!(entries(&skills(&workspace)), ["kit-a"]);
}

#[test]
fn an_edited_copy_is_replaced() {
    let (_tree, workspace, src) = tree();
    run(&workspace, Some(&src)).result.unwrap();
    let edited = skills(&workspace).join("kit-a/assets/x.txt");
    fs::write(&edited, "mine").unwrap();
    let pass = run(&workspace, Some(&src));
    pass.result.expect("installed");
    assert_eq!(pass.events, updated());
    assert_eq!(fs::read_to_string(&edited).unwrap(), "x1");
}

#[test]
fn a_crlf_source_naming_the_skill_is_copied_again_on_every_run() {
    let (_tree, workspace, src) = tree();
    let crlf = "---\r\nname: kit-a\r\n---\r\nbody\r\n";
    fs::write(src[0].dir.join("SKILL.md"), crlf).unwrap();
    let first = run(&workspace, Some(&src));
    assert_eq!(first.events, created());
    for _ in 0..2 {
        let pass = run(&workspace, Some(&src));
        pass.result.expect("installed");
        assert_eq!(pass.events, updated());
    }
    let copy = skills(&workspace).join("kit-a/SKILL.md");
    assert_eq!(fs::read_to_string(copy).unwrap(), crlf);
    assert_eq!(entries(&skills(&workspace)), ["kit-a"]);
}

#[test]
fn a_link_to_a_differing_directory_is_refused_and_the_directory_is_unchanged() {
    let (tree, workspace, mut src) = tree();
    src.push(SourceSkill {
        dir: src[0].dir.clone(),
        installed: "kit-b".to_owned(),
    });
    let other = tree.root().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("keep"), "mine").unwrap();
    fs::create_dir_all(skills(&workspace)).unwrap();
    symlink(&other, skills(&workspace).join("kit-a")).unwrap();
    let pass = run(&workspace, Some(&src));
    let Err(InstallError::NotACopy { name }) = pass.result else {
        panic!("not refused");
    };
    assert_eq!(name, "kit-a");
    assert_eq!(pass.events, []);
    assert_eq!(entries(&other), ["keep"]);
    assert_eq!(fs::read_to_string(other.join("keep")).unwrap(), "mine");
    assert!(!skills(&workspace).join("kit-b").exists());
}

#[test]
fn a_file_at_the_destination_is_refused() {
    let (_tree, workspace, src) = tree();
    fs::create_dir_all(skills(&workspace)).unwrap();
    fs::write(skills(&workspace).join("kit-a"), "x").unwrap();
    assert!(matches!(
        run(&workspace, Some(&src)).result,
        Err(InstallError::NotACopy { .. })
    ));
}

#[test]
fn owned_directories_not_installed_are_pruned_and_the_rest_stays() {
    let (tree, workspace, src) = tree();
    let dir = skills(&workspace);
    for name in [
        "kit-old",
        "kit-.winter-staging-x1",
        "kit-x-.winter-staging-x1",
    ] {
        fs::create_dir_all(dir.join(name)).unwrap();
        fs::write(dir.join(name).join("f"), "").unwrap();
    }
    fs::write(dir.join("kit-note"), "").unwrap();
    symlink("nowhere", dir.join("kit-gone")).unwrap();
    let live = tree.root().join("live");
    fs::create_dir_all(&live).unwrap();
    symlink(&live, dir.join("other-link")).unwrap();
    let pass = run(&workspace, Some(&src));
    pass.result.expect("installed");
    assert_eq!(
        pass.events,
        [
            (Action::SkillCreated, "kit-a".to_owned()),
            (Action::SkillRemoved, "kit-.winter-staging-x1".to_owned()),
            (Action::SkillRemoved, "kit-old".to_owned()),
        ]
    );
    assert_eq!(
        entries(&dir),
        [
            "kit-a",
            "kit-gone",
            "kit-note",
            "kit-x-.winter-staging-x1",
            "other-link"
        ]
    );
}

#[test]
fn an_owned_link_to_a_directory_fails_the_pass() {
    let (tree, workspace, src) = tree();
    let dir = skills(&workspace);
    fs::create_dir_all(dir.join("kit-old")).unwrap();
    let live = tree.root().join("live");
    fs::create_dir_all(&live).unwrap();
    symlink(&live, dir.join("kit-l")).unwrap();
    let pass = run(&workspace, Some(&src));
    let Err(InstallError::CopyIsLink { name }) = pass.result else {
        panic!("not refused");
    };
    assert_eq!(name, "kit-l");
    assert!(live.exists());
    assert!(
        dir.join("kit-old").exists(),
        "the prune stopped at the link"
    );
}

#[test]
fn with_no_source_an_absent_directory_stays_absent() {
    let (_tree, workspace, _src) = tree();
    let pass = run(&workspace, None);
    pass.result.expect("pruned");
    assert!(!skills(&workspace).exists());
}

/// A write port that does what `OsFiles` does, except one call, which fails with a raw OS error.
struct Failing {
    call: &'static str,
    errno: i32,
    /// An entry made at the destination of a `rename_new` before it fails: another run's.
    competing: Option<PathBuf>,
    /// Remove the completed stage immediately before its transform reads it.
    lose_stage: bool,
    /// Try to publish the original staging name when recursive deletion starts.
    publish_during_remove: Option<(PathBuf, PathBuf)>,
}

impl Failing {
    fn new(call: &'static str, errno: i32) -> Self {
        Self {
            call,
            errno,
            competing: None,
            lose_stage: false,
            publish_during_remove: None,
        }
    }

    fn fail(&self, call: &str) -> io::Result<()> {
        match call == self.call {
            true => Err(io::Error::from_raw_os_error(self.errno)),
            false => Ok(()),
        }
    }
}

impl WriteFiles for Failing {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        OsFiles.create_dir_all(path)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        self.fail("remove")?;
        if let Some((stage, destination)) = &self.publish_during_remove {
            assert_ne!(
                path, stage,
                "recursive deletion must operate on a detached name"
            );
            let opened = fs::File::open(path)?;
            let error = OsFiles
                .rename_new(stage, destination)
                .expect_err("the publisher must lose its original staging name before deletion");
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(opened.metadata()?.is_dir());
        }
        OsFiles.remove(path)
    }
    fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
        OsFiles.remove_empty_dir(path)
    }
    fn update(&self, path: &Path, edit: &mut Edit<'_>) -> io::Result<bool> {
        if self.lose_stage {
            let stage = path.parent().expect("staged file has a parent");
            assert!(stage.join("assets/x.txt").is_file(), "copy completed");
            let workspace = stage.ancestors().nth(3).expect("workspace ancestor");
            let prune = run(workspace, None);
            prune.result.expect("competing prune succeeds");
            assert_eq!(prune.events.len(), 1);
            assert_eq!(prune.events[0].0, Action::SkillRemoved);
            assert!(!stage.exists(), "competing prune removed this stage");
        }
        if self.call == "update" {
            assert!(path.is_file(), "injected failure is not a lost stage");
        }
        self.fail("update")?;
        OsFiles.update(path, edit)
    }
    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        OsFiles.symlink(target, link)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        OsFiles.rename(from, to)
    }
    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        if let Some(entry) = &self.competing {
            fs::create_dir_all(to)?;
            fs::write(to.join(entry), "theirs")?;
        }
        self.fail("rename_new")?;
        OsFiles.rename_new(from, to)
    }
    fn exchange(&self, first: &Path, second: &Path) -> io::Result<()> {
        self.fail("exchange")?;
        OsFiles.exchange(first, second)
    }
    fn copy_tree(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.fail("copy_tree")?;
        if self.call == "source_disappears" {
            OsFiles.remove(from)?;
        }
        OsFiles.copy_tree(from, to)
    }
    fn replace(&self, path: &Path, mode: Option<u32>, content: &[u8]) -> io::Result<()> {
        OsFiles.replace(path, mode, content)
    }
    fn writable_mode(&self, path: &Path) -> io::Result<u32> {
        OsFiles.writable_mode(path)
    }
}

const EINVAL: i32 = 22;
const ENOENT: i32 = 2;
const EIO: i32 = 5;
const ENOTSUP: i32 = 95;

#[test]
fn a_stage_lost_before_transform_is_not_recreated_and_published_empty() {
    let (_tree, workspace, src) = tree();
    let writer = Failing {
        lose_stage: true,
        ..Failing::new("", EIO)
    };
    let pass = run_with(&workspace, Some(&src), &writer);
    let Err(InstallError::StageUpdate { path, source }) = pass.result else {
        panic!("the missing staged skill must fail the copy");
    };
    assert_eq!(source.kind(), io::ErrorKind::NotFound);
    assert_eq!(path.file_name().unwrap(), "SKILL.md");
    assert_eq!(path.parent().unwrap().parent().unwrap(), skills(&workspace));
    assert!(
        path.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("kit-.winter-staging-")
    );
    assert!(pass.events.is_empty());
    assert!(entries(&skills(&workspace)).is_empty());
    run(&workspace, Some(&src))
        .result
        .expect("next run repairs");
    assert_eq!(asset(&workspace), "x1");
}

#[test]
fn unrelated_copy_enoent_keeps_its_source_and_destination_context() {
    let (_tree, workspace, src) = tree();
    let pass = run_with(&workspace, Some(&src), &Failing::new("copy_tree", ENOENT));
    let error = pass.result.expect_err("injected copy failure");
    let message = error.to_string();
    let InstallError::Copy { from, to, source } = error else {
        panic!("copy failure must not be reported as a staged update");
    };
    assert_eq!(from, src[0].dir);
    assert_eq!(to.parent().unwrap(), skills(&workspace));
    assert_eq!(source.raw_os_error(), Some(ENOENT));
    assert_eq!(
        message,
        format!(
            "copy skill tree {} to {}: {source}",
            from.display(),
            to.display()
        )
    );
    assert!(pass.events.is_empty());
    assert!(entries(&skills(&workspace)).is_empty());
}

#[test]
fn a_missing_copy_source_names_the_source_operation_not_a_pruned_stage() {
    let (_tree, workspace, src) = tree();
    let pass = run_with(
        &workspace,
        Some(&src),
        &Failing::new("source_disappears", ENOENT),
    );
    let error = pass.result.expect_err("source removed before copy");
    let message = error.to_string();
    let InstallError::Copy { from, to, source } = error else {
        panic!("source failure belongs to copying, not staging update");
    };
    assert_eq!(from, src[0].dir);
    assert_eq!(to.parent().unwrap(), skills(&workspace));
    assert_eq!(source.kind(), io::ErrorKind::NotFound);
    assert_eq!(
        message,
        format!(
            "copy skill tree {} to {}: metadata {}: No such file or directory (os error 2)",
            from.display(),
            to.display(),
            from.display()
        )
    );
    assert!(pass.events.is_empty());
    assert!(entries(&skills(&workspace)).is_empty());
}

#[test]
fn staged_update_context_does_not_claim_that_an_unrelated_failure_was_a_prune() {
    for errno in [ENOENT, EIO] {
        let (_tree, workspace, src) = tree();
        let pass = run_with(&workspace, Some(&src), &Failing::new("update", errno));
        let error = pass
            .result
            .expect_err("injected update failure with stage present");
        let message = error.to_string();
        let InstallError::StageUpdate { path, source } = error else {
            panic!("update failure retains operation context");
        };
        assert_eq!(source.raw_os_error(), Some(errno));
        assert_eq!(path.parent().unwrap().parent().unwrap(), skills(&workspace));
        assert_eq!(
            message,
            format!("update staged skill {}: {source}", path.display())
        );
        assert!(!message.contains("prune"), "context is not causal proof");
        assert!(pass.events.is_empty());
        assert!(entries(&skills(&workspace)).is_empty());
        run(&workspace, Some(&src)).result.expect("repair");
        assert_eq!(asset(&workspace), "x1");
    }
}

#[test]
fn pruning_detaches_staging_before_a_recursive_remover_can_follow_it_into_publication() {
    for errno in [0, ENOTSUP] {
        let (_tree, workspace, src) = tree();
        let dir = skills(&workspace);
        fs::create_dir_all(&dir).unwrap();
        let stage = dir.join("kit-.winter-staging-competing");
        OsFiles.copy_tree(&src[0].dir, &stage).unwrap();
        let destination = dir.join("kit-a");
        let writer = Failing {
            publish_during_remove: Some((stage, destination.clone())),
            ..Failing::new(if errno == 0 { "" } else { "rename_new" }, errno)
        };
        let pass = run_with(&workspace, None, &writer);
        pass.result.expect("pruned");
        assert_eq!(
            pass.events,
            [(
                Action::SkillRemoved,
                "kit-.winter-staging-competing".to_owned()
            )]
        );
        assert!(!destination.exists(), "the racing publication was refused");
        assert!(entries(&dir).is_empty());
        run(&workspace, Some(&src))
            .result
            .expect("next run repairs");
        assert_eq!(asset(&workspace), "x1");
    }
}

/// A tree whose copy of `a` holds the asset `x1` and whose source now holds `x2`.
fn stale() -> (TempTree, PathBuf, Vec<SourceSkill>) {
    let (tree, workspace, src) = tree();
    run(&workspace, Some(&src)).result.unwrap();
    fs::write(src[0].dir.join("assets/x.txt"), "x2").unwrap();
    (tree, workspace, src)
}

fn asset(workspace: &Path) -> String {
    fs::read_to_string(skills(workspace).join("kit-a/assets/x.txt")).unwrap()
}

#[test]
fn a_failing_copy_leaves_the_destination_and_no_staging_entry() {
    let (_tree, workspace, src) = stale();
    let pass = run_with(&workspace, Some(&src), &Failing::new("copy_tree", EIO));
    let Err(InstallError::Copy { source: error, .. }) = pass.result else {
        panic!("not the io error");
    };
    assert_eq!(error.raw_os_error(), Some(EIO));
    assert_eq!(asset(&workspace), "x1");
    assert_eq!(entries(&skills(&workspace)), ["kit-a"]);
}

#[test]
fn a_swap_the_filesystem_cannot_make_takes_the_fallback() {
    let (_tree, workspace, src) = stale();
    let pass = run_with(&workspace, Some(&src), &Failing::new("exchange", EINVAL));
    pass.result.expect("installed");
    assert_eq!(pass.events, updated());
    assert_eq!(asset(&workspace), "x2");
    assert_eq!(entries(&skills(&workspace)), ["kit-a"]);
}

#[test]
fn a_swap_that_fails_otherwise_leaves_the_old_tree_whole() {
    let (_tree, workspace, src) = stale();
    let pass = run_with(&workspace, Some(&src), &Failing::new("exchange", EIO));
    assert!(
        matches!(pass.result, Err(InstallError::Publish { source, operation: "exchange", .. }) if source.raw_os_error() == Some(EIO))
    );
    assert_eq!(pass.events, []);
    assert_eq!(asset(&workspace), "x1");
    assert_eq!(
        fs::read_to_string(skills(&workspace).join("kit-a/SKILL.md")).unwrap(),
        NAMED
    );
    assert_eq!(entries(&skills(&workspace)), ["kit-a"]);
}

#[test]
fn a_rename_without_flags_fails_over_an_entry_another_run_put_there() {
    let (_tree, workspace, src) = tree();
    let double = Failing {
        competing: Some(PathBuf::from("theirs")),
        ..Failing::new("rename_new", ENOTSUP)
    };
    let pass = run_with(&workspace, Some(&src), &double);
    let Err(InstallError::Publish {
        source: error,
        operation: "rename",
        ..
    }) = pass.result
    else {
        panic!("not the io error");
    };
    assert_eq!(error.raw_os_error(), Some(39), "ENOTEMPTY");
    assert_eq!(pass.events, []);
    assert_eq!(entries(&skills(&workspace)), ["kit-a"]);
    assert_eq!(entries(&skills(&workspace).join("kit-a")), ["theirs"]);
}

#[test]
fn an_old_tree_that_cannot_be_removed_stays_for_the_next_prune() {
    let (_tree, workspace, src) = stale();
    let pass = run_with(&workspace, Some(&src), &Failing::new("remove", EIO));
    assert!(matches!(pass.result, Err(InstallError::Io(_))));
    assert_eq!(pass.events, updated());
    assert_eq!(asset(&workspace), "x2");
    let left: Vec<String> = entries(&skills(&workspace))
        .into_iter()
        .filter(|name| name != "kit-a")
        .collect();
    assert_eq!(left.len(), 1);
    assert!(left[0].starts_with("kit-.winter-staging-"));
    assert_eq!(
        fs::read_to_string(skills(&workspace).join(&left[0]).join("assets/x.txt")).unwrap(),
        "x1"
    );

    let next = run(&workspace, Some(&src));
    next.result.expect("installed");
    assert_eq!(next.events, [(Action::SkillRemoved, left[0].clone())]);
    assert_eq!(entries(&skills(&workspace)), ["kit-a"]);
}

/// The text of `kit-a`'s two files read through one handle on the directory, or `None` when the tree went
/// while it was read.
fn read_whole(dir: &Path) -> Option<(String, String)> {
    use rustix::fs::{Mode, OFlags, openat};
    use std::io::Read;

    let handle = fs::File::open(dir).ok()?;
    let read = |name: &str| -> Option<String> {
        let fd = openat(&handle, name, OFlags::RDONLY, Mode::empty()).ok()?;
        let mut text = String::new();
        fs::File::from(fd).read_to_string(&mut text).ok()?;
        Some(text)
    };
    Some((read("SKILL.md")?, read("x.txt")?))
}

/// A source whose `a` holds `marker` in both of its files.
fn marked(root: &Path, marker: &str) -> Vec<SourceSkill> {
    let dir = root.join("a");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), format!("marker {marker}\n")).unwrap();
    fs::write(dir.join("x.txt"), marker).unwrap();
    vec![SourceSkill {
        dir,
        installed: "kit-a".to_owned(),
    }]
}

#[test]
fn two_runs_at_once_leave_one_tree_whole_for_a_reader() {
    let tree = TempTree::new().expect("a tree");
    let workspace = tree.workspace_dir();
    let sources = [
        marked(&tree.root().join("one"), "one"),
        marked(&tree.root().join("two"), "two"),
    ];
    let copy = skills(&workspace).join("kit-a");
    run(&workspace, Some(&sources[0]))
        .result
        .expect("baseline copy");
    let seen = concurrent_copies(
        sources.len(),
        |index, _round| match run(&workspace, Some(&sources[index])).result {
            Ok(())
            | Err(
                InstallError::Io(_)
                | InstallError::Copy { .. }
                | InstallError::StageUpdate { .. }
                | InstallError::Publish { .. },
            ) => {}
            Err(other) => panic!("not a write failure: {other}"),
        },
        |required| {
            let whole = read_whole(&copy);
            if required {
                assert!(whole.is_some(), "concurrent writers leave a whole copy");
            }
            if let Some((skill, asset)) = &whole {
                assert!(skill.contains(asset), "mixed tree: {skill:?} {asset:?}");
            }
            whole.is_some()
        },
    )
    .expect("concurrent copy workers finish");
    assert!(seen > 0, "reader must observe a whole copy");
    let finished = ReadFiles::read(&OsFiles, &copy.join("x.txt"))
        .unwrap()
        .map(|bytes| String::from_utf8(bytes).unwrap());
    let skill = fs::read_to_string(copy.join("SKILL.md")).unwrap();
    assert!(matches!(finished.as_deref(), Some("one" | "two")));
    assert!(skill.contains(finished.as_deref().unwrap()), "{skill:?}");
}

/// Each handshake endpoint has exactly one owner. An exiting worker drops its endpoint,
/// releasing its peer even on panic; all joins are collected before reporting a failure.
fn concurrent_copies(
    count: usize,
    write: impl Fn(usize, usize) + Sync,
    read: impl Fn(bool) -> bool + Sync,
) -> Result<usize, &'static str> {
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let mut ready = Vec::new();
        let mut release = Vec::new();
        let mut writers = Vec::new();
        for index in 0..count {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            ready.push(ready_rx);
            release.push(release_tx);
            let write = &write;
            writers.push(scope.spawn(move || -> Result<(), &'static str> {
                for round in 0..40 {
                    write(index, round);
                    if round == 0 {
                        ready_tx.send(()).map_err(|_| "reader stopped")?;
                        release_rx.recv().map_err(|_| "reader stopped")?;
                    }
                }
                Ok(())
            }));
        }
        let done = &done;
        let read = &read;
        let reader = scope.spawn(move || {
            for signal in ready {
                signal.recv().map_err(|_| "writer stopped")?;
            }
            // Writers have attempted a copy and cannot finish until this whole-copy
            // observation succeeds, so this is not merely a baseline or post-join read.
            assert!(read(true), "reader must observe a whole copy");
            let mut seen = 1;
            for signal in release {
                signal.send(()).map_err(|_| "writer stopped")?;
            }
            while !done.load(Ordering::Acquire) {
                seen += usize::from(read(false));
            }
            Ok(seen)
        });
        let results: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
        done.store(true, Ordering::Release);
        let observation = reader.join();
        // Prefer the original panic to the peer's consequent disconnection.
        if results.iter().any(Result::is_err) {
            return Err("writer panicked");
        }
        let observation = observation.map_err(|_| "reader panicked")?;
        for result in results {
            result.map_err(|_| "writer panicked")??;
        }
        observation
    })
}

#[test]
fn concurrent_copy_reader_failure_releases_waiting_writers() {
    let result = concurrent_copies(
        2,
        |_, _| {},
        |required| {
            assert!(!required, "injected whole-copy observation failure");
            true
        },
    );
    assert_eq!(result, Err("reader panicked"));
}

#[test]
fn concurrent_copy_writer_failure_releases_reader_and_other_writer() {
    let result = concurrent_copies(
        2,
        |index, round| {
            assert!(index != 1 || round != 0, "injected first-write failure");
        },
        |_| panic!("reader must not observe before both writers report ready"),
    );
    assert_eq!(result, Err("writer panicked"));
}
