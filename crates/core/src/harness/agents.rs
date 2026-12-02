//! Writing and pruning the copies of agents in the harness agent directories.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use super::{HARNESSES, RetractOutcome, agents_dir};
use crate::bootstrap::{Action, Emit, InitEvent};
use crate::files::{ReadFiles, WriteFiles};
use crate::termination::Termination;

/// What a write did to a copy, `None` when it left the file as it was.
pub(crate) type Written = Option<Action>;

/// Writes `bytes` to the copy at `path`, and tells what became of it.
///
/// A symbolic link, dangling included, is replaced by the file and never followed. A file with equal bytes is
/// left alone. A file that cannot be read but can be opened for writing is replaced and keeps its mode.
pub(crate) fn write<F>(files: &F, path: &Path, bytes: &[u8]) -> io::Result<Written>
where
    F: ReadFiles + WriteFiles,
{
    if files.read_link(path)?.is_some() {
        files.replace(path, None, bytes)?;
        return Ok(Some(Action::AgentUpdated));
    }
    if files.is_dir(path) {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "a directory is at the path of the agent copy",
        ));
    }
    match files.read(path) {
        Ok(Some(current)) if current == bytes => Ok(None),
        Ok(Some(_)) => {
            files.update(path, &mut |_| Some(bytes.to_vec()))?;
            Ok(Some(Action::AgentUpdated))
        }
        Ok(None) => {
            files.update(path, &mut |_| Some(bytes.to_vec()))?;
            Ok(Some(Action::AgentCreated))
        }
        Err(_) => {
            let mode = files.writable_mode(path)?;
            files.replace(path, Some(mode), bytes)?;
            Ok(Some(Action::AgentUpdated))
        }
    }
}

/// Why a prune stopped.
#[derive(Debug)]
pub(crate) enum PruneError {
    /// The directory cannot be listed.
    List(io::Error),
    /// The entry cannot be removed.
    Remove(io::Error),
}

/// What a prune removed, and what stopped it.
#[derive(Debug)]
pub(crate) struct Pruned {
    pub(crate) removed: Vec<PathBuf>,
    pub(crate) stopped: Option<PruneError>,
}

/// Removes from `dir` each file or symbolic link named `<prefix>-…` that is not in `live`, in the order of
/// their names. A directory is never removed, and no directory is nothing to prune.
pub(crate) fn prune<F>(files: &F, dir: &Path, prefix: &str, live: &HashSet<String>) -> Pruned
where
    F: ReadFiles + WriteFiles,
{
    let mut pruned = Pruned {
        removed: Vec::new(),
        stopped: None,
    };
    if !files.is_dir(dir) {
        return pruned;
    }
    let mut names = match files.entries(dir) {
        Ok(names) => names,
        Err(error) => {
            pruned.stopped = Some(PruneError::List(error));
            return pruned;
        }
    };
    names.sort();
    let owned = format!("{prefix}-");
    for name in names {
        if !name.as_encoded_bytes().starts_with(owned.as_bytes())
            || name.to_str().is_some_and(|name| live.contains(name))
        {
            continue;
        }
        let path = dir.join(&name);
        let link = files.read_link(&path).is_ok_and(|target| target.is_some());
        if !link && !files.is_file(&path) {
            continue;
        }
        if let Err(error) = files.remove(&path) {
            pruned.stopped = Some(PruneError::Remove(error));
            return pruned;
        }
        pruned.removed.push(path);
    }
    pruned
}

/// Removes every copy `prefix` owns from each harness's agent directory under `root`, each removal an
/// `AgentRemoved` of `owner`.
pub(crate) fn retract_agents<F>(
    files: &F,
    root: &Path,
    owner: &str,
    prefix: &str,
    emit: &mut Emit<'_>,
) -> Result<RetractOutcome, Termination>
where
    F: ReadFiles + WriteFiles,
{
    for vendor in HARNESSES {
        let dir = root.join(agents_dir(vendor));
        let pruned = prune(files, &dir, prefix, &HashSet::new());
        for path in &pruned.removed {
            emit(InitEvent::RepoAction {
                repo: owner.to_owned(),
                location: path.display().to_string(),
                action: Action::AgentRemoved,
                detail: String::new(),
            })?;
        }
        match pruned.stopped {
            Some(PruneError::List(_)) => return Ok(RetractOutcome::Failed),
            Some(PruneError::Remove(_)) => return Ok(RetractOutcome::Stopped),
            None => {}
        }
    }
    Ok(RetractOutcome::Done)
}

#[cfg(test)]
mod tests {
    use winter_workspace_test_support::{
        TempTree, mode_of, modified_of, set_mode, set_modified_to,
    };

    use super::*;
    use crate::files::{Edit, OsFiles};

    fn tree() -> TempTree {
        TempTree::new().unwrap()
    }

    fn put(path: &Path, bytes: &[u8]) {
        OsFiles.update(path, &mut |_| Some(bytes.to_vec())).unwrap();
    }

    fn read(path: &Path) -> Vec<u8> {
        OsFiles.read(path).unwrap().unwrap()
    }

    fn mkdir(path: &Path) {
        OsFiles.create_dir_all(path).unwrap();
    }

    fn link(target: &Path, at: &Path) {
        OsFiles.symlink(target, at).unwrap();
    }

    #[test]
    fn a_link_to_a_canonical_file_is_replaced_and_the_canonical_file_is_untouched() {
        let tree = tree();
        let canonical = tree.root().join("canonical.md");
        put(&canonical, ("canon").as_ref());
        let before = modified_of(&canonical);
        let dir = tree.root().join("agents");
        mkdir(&dir);
        let copy = dir.join("kit-a.md");
        link(&canonical, &copy);

        let written = write(&OsFiles, &copy, b"new").unwrap();

        assert_eq!(written, Some(Action::AgentUpdated));
        assert!(!copy.is_symlink());
        assert_eq!(read(&copy), b"new");
        assert_eq!(read(&canonical), b"canon");
        assert_eq!(modified_of(&canonical), before);
    }

    #[test]
    fn a_dangling_link_is_replaced() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        link(&tree.root().join("gone"), &copy);

        assert_eq!(
            write(&OsFiles, &copy, b"new").unwrap(),
            Some(Action::AgentUpdated)
        );
        assert_eq!(read(&copy), b"new");
        assert!(!copy.is_symlink());
    }

    #[test]
    fn equal_bytes_leave_the_modification_time_and_emit_nothing() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        put(&copy, ("same").as_ref());
        set_modified_to(&copy, 1_000_000);
        let before = modified_of(&copy);

        assert_eq!(write(&OsFiles, &copy, b"same").unwrap(), None);
        assert_eq!(modified_of(&copy), before);
    }

    #[test]
    fn other_bytes_replace_the_file_and_it_keeps_its_mode() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        put(&copy, ("old").as_ref());
        set_mode(&copy, 0o640);

        assert_eq!(
            write(&OsFiles, &copy, b"new").unwrap(),
            Some(Action::AgentUpdated)
        );
        assert_eq!(read(&copy), b"new");
        assert_eq!(mode_of(&copy), 0o640);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_replaced_and_keeps_its_mode() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        put(&copy, ("old").as_ref());
        set_mode(&copy, 0o200);
        if OsFiles.read(&copy).is_ok() {
            // Root reads whatever the mode says; the row cannot be set up.
            return;
        }

        assert_eq!(
            write(&OsFiles, &copy, b"new").unwrap(),
            Some(Action::AgentUpdated)
        );
        assert_eq!(mode_of(&copy), 0o200);
        set_mode(&copy, 0o600);
        assert_eq!(read(&copy), b"new");
    }

    #[test]
    fn an_absent_file_is_created() {
        let tree = tree();
        let copy = tree.root().join("agents").join("kit-a.md");

        assert_eq!(
            write(&OsFiles, &copy, b"new").unwrap(),
            Some(Action::AgentCreated)
        );
        assert_eq!(read(&copy), b"new");
    }

    #[test]
    fn a_directory_at_the_path_is_an_error_and_stays() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        mkdir(&copy);

        assert!(write(&OsFiles, &copy, b"new").is_err());
        assert!(copy.is_dir());
    }

    #[test]
    fn two_writers_and_a_reader_see_only_whole_contents() {
        let tree = tree();
        let copy = tree.root().join("kit-a.md");
        let (first, second) = ("a".repeat(64 * 1024), "b".repeat(48 * 1024));
        write(&OsFiles, &copy, first.as_bytes()).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);

        std::thread::scope(|scope| {
            let writers: Vec<_> = [&first, &second]
                .into_iter()
                .map(|content| {
                    let copy = &copy;
                    scope.spawn(move || {
                        for _ in 0..200 {
                            write(&OsFiles, copy, content.as_bytes()).unwrap();
                        }
                    })
                })
                .collect();
            let reader = scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let read = read(&copy);
                    assert!(read == first.as_bytes() || read == second.as_bytes());
                }
            });
            for writer in writers {
                writer.join().unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            reader.join().unwrap();
        });
    }

    fn live(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn listed(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = OsFiles
            .entries(dir)
            .unwrap()
            .into_iter()
            .map(|name| name.into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn prune_removes_owned_files_and_links_and_nothing_else() {
        let tree = tree();
        let dir = tree.root().join("agents");
        mkdir(&dir);
        let outside = tree.root().join("outside.md");
        put(&outside, ("outside").as_ref());
        for name in ["kit-a.md", "kit-b.md", "kit.md", "other-a.md"] {
            put(&dir.join(name), (name).as_ref());
        }
        link(&tree.root().join("gone"), &dir.join("kit-c.md"));
        link(&outside, &dir.join("kit-d.md"));
        mkdir(&dir.join("kit-e"));

        let pruned = prune(&OsFiles, &dir, "kit", &live(&["kit-a.md"]));

        assert!(pruned.stopped.is_none());
        assert_eq!(
            pruned.removed,
            ["kit-b.md", "kit-c.md", "kit-d.md"].map(|name| dir.join(name))
        );
        assert_eq!(listed(&dir), ["kit-a.md", "kit-e", "kit.md", "other-a.md"]);
        assert_eq!(read(&outside), b"outside");
    }

    #[test]
    fn prune_of_an_absent_directory_is_no_error() {
        let tree = tree();
        let pruned = prune(&OsFiles, &tree.root().join("none"), "kit", &live(&[]));
        assert!(pruned.removed.is_empty() && pruned.stopped.is_none());
    }

    #[test]
    fn prune_follows_an_agent_directory_that_is_a_link() {
        let tree = tree();
        let real = tree.root().join("real");
        mkdir(&real);
        put(&real.join("kit-a.md"), ("a").as_ref());
        let dir = tree.root().join("agents");
        link(&real, &dir);

        let pruned = prune(&OsFiles, &dir, "kit", &live(&[]));

        assert_eq!(pruned.removed, [dir.join("kit-a.md")]);
        assert!(listed(&real).is_empty());
    }

    /// Files whose removal fails under one directory.
    struct Refusing<'a> {
        under: &'a str,
    }

    impl ReadFiles for Refusing<'_> {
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
        fn entries(&self, path: &Path) -> io::Result<Vec<std::ffi::OsString>> {
            OsFiles.entries(path)
        }
        fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
            OsFiles.read_link(path)
        }
    }

    impl WriteFiles for Refusing<'_> {
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            OsFiles.create_dir_all(path)
        }
        fn remove(&self, path: &Path) -> io::Result<()> {
            if path.to_string_lossy().contains(self.under) {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            OsFiles.remove(path)
        }
        fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
            OsFiles.remove_empty_dir(path)
        }
        fn update(&self, path: &Path, edit: &mut Edit<'_>) -> io::Result<bool> {
            OsFiles.update(path, edit)
        }
        fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
            OsFiles.symlink(target, link)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsFiles.rename(from, to)
        }
        fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsFiles.rename_new(from, to)
        }
        fn exchange(&self, first: &Path, second: &Path) -> io::Result<()> {
            OsFiles.exchange(first, second)
        }
        fn copy_tree(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsFiles.copy_tree(from, to)
        }
        fn replace(&self, path: &Path, mode: Option<u32>, content: &[u8]) -> io::Result<()> {
            OsFiles.replace(path, mode, content)
        }
        fn writable_mode(&self, path: &Path) -> io::Result<u32> {
            OsFiles.writable_mode(path)
        }
    }

    fn copies(root: &Path) {
        for vendor in HARNESSES {
            let dir = root.join(agents_dir(vendor));
            mkdir(&dir);
            put(&dir.join("kit-a.md"), ("a").as_ref());
        }
    }

    fn retract(
        files: &impl WriteAndRead,
        root: &Path,
    ) -> (RetractOutcome, Vec<(String, String, Action)>) {
        let mut events = Vec::new();
        let outcome = files
            .retract(root, &mut |event| {
                if let InitEvent::RepoAction {
                    repo,
                    location,
                    action,
                    ..
                } = event
                {
                    events.push((repo, location, action));
                }
                Ok(())
            })
            .unwrap_or_else(|_| panic!("the sink refused"));
        (outcome, events)
    }

    trait WriteAndRead {
        fn retract(&self, root: &Path, emit: &mut Emit<'_>) -> Result<RetractOutcome, Termination>;
    }

    impl<F: ReadFiles + WriteFiles> WriteAndRead for F {
        fn retract(&self, root: &Path, emit: &mut Emit<'_>) -> Result<RetractOutcome, Termination> {
            retract_agents(self, root, "kit", "kit", emit)
        }
    }

    #[test]
    fn retraction_removes_the_copies_of_every_harness() {
        let tree = tree();
        copies(tree.root());

        let (outcome, events) = retract(&OsFiles, tree.root());

        assert!(matches!(outcome, RetractOutcome::Done));
        assert_eq!(events.len(), 3);
        for (vendor, (repo, location, action)) in HARNESSES.into_iter().zip(&events) {
            assert_eq!(repo, "kit");
            assert_eq!(
                *location,
                tree.root()
                    .join(agents_dir(vendor))
                    .join("kit-a.md")
                    .display()
                    .to_string()
            );
            assert_eq!(*action, Action::AgentRemoved);
            assert!(
                !tree
                    .root()
                    .join(agents_dir(vendor))
                    .join("kit-a.md")
                    .exists()
            );
        }
    }

    #[test]
    fn a_removal_that_fails_stops_the_retraction_and_leaves_the_later_harnesses() {
        let tree = tree();
        copies(tree.root());

        let (outcome, events) = retract(
            &Refusing {
                under: ".codex/agents",
            },
            tree.root(),
        );

        assert!(matches!(outcome, RetractOutcome::Stopped));
        assert_eq!(events.len(), 1);
        assert!(!tree.root().join(".claude/agents/kit-a.md").exists());
        assert!(tree.root().join(".codex/agents/kit-a.md").exists());
        assert!(tree.root().join(".opencode/agent/kit-a.md").exists());
    }

    #[test]
    fn a_directory_that_cannot_be_listed_fails_the_retraction_without_an_event() {
        let tree = tree();
        copies(tree.root());
        let dir = tree.root().join(".claude/agents");
        set_mode(&dir, 0o000);
        let listable = OsFiles.entries(&dir).is_ok();

        let (outcome, events) = retract(&OsFiles, tree.root());

        set_mode(&dir, 0o755);
        if listable {
            // Root lists whatever the mode says; the row cannot be set up.
            return;
        }
        assert!(matches!(outcome, RetractOutcome::Failed));
        assert!(events.is_empty());
    }
}
