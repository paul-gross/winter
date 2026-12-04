//! One resolution of extension membership per configuration snapshot, counted at the file port.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use winter_workspace_core::{
    Diagnostics, Homes, Log, NoTrace, OsFiles, OsPrograms, PinPorts, ProcessEnv, PruneEnd,
    PruneRequest, ReadFiles, collect, prune, reconcile, survey,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

/// Counts the `is_file` probes of paths that end in `winter-ext.toml`.
struct Counting {
    manifests: AtomicUsize,
}

impl Counting {
    fn new() -> Self {
        Self {
            manifests: AtomicUsize::new(0),
        }
    }

    fn take(&self) -> usize {
        self.manifests.swap(0, Ordering::SeqCst)
    }
}

impl ReadFiles for Counting {
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        OsFiles.read(path)
    }
    fn is_file(&self, path: &Path) -> bool {
        if path.ends_with("winter-ext.toml") {
            self.manifests.fetch_add(1, Ordering::SeqCst);
        }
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
        OsFiles.entries(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        OsFiles.read_link(path)
    }
}

const CONFIG: &str = "[[project_repository]]\nname = 'api'\n\
    [[project_repository]]\nname = 'web'\n\
    [[standalone_repository]]\nname = 'lib'\n";

#[test]
fn each_command_resolves_once_per_snapshot_and_init_twice_and_once_more_to_dispatch_hooks() {
    let tree = TempTree::new().expect("tree");
    let git = Git::new(&tree).expect("git");
    let root = WorkspaceBuilder::new(&tree)
        .config(CONFIG)
        .root_repository("")
        .build()
        .expect("workspace")
        .root;
    git.bare_remote(
        "old",
        "main",
        &[CommitSpec {
            message: "seed".into(),
            files: vec![("README".into(), b"fixture\n".to_vec())],
            ..CommitSpec::default()
        }],
    )
    .expect("remote");
    git.clone_remote("old", &root.join("projects/old"))
        .expect("an undeclared clone");

    let env = ProcessEnv::from_vars(
        tree.env()
            .variables()
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
    );
    let programs = OsPrograms::new(&env, false);
    let files = Counting::new();
    let ports = PinPorts {
        files: &files,
        writer: &OsFiles,
        programs: &programs,
        tracer: &NoTrace,
    };
    let homes = Homes {
        own: None,
        user: |_| None,
    };
    let mut err = Vec::new();
    let mut diagnostics = Diagnostics {
        err: &mut err,
        log: Log::DEFAULT,
    };

    let _ = collect(&ports, &env, &mut diagnostics, &root, &[], 0);
    assert_eq!(files.take(), 3, "status");

    let request = PruneRequest {
        dry_run: false,
        force: true,
        json: false,
    };
    let scanned = survey(&ports, &mut diagnostics, &root, request).expect("survey");
    let end = prune(&ports, &homes, &mut diagnostics, &scanned, &mut |_, _| {
        Ok(())
    });
    assert!(matches!(end, PruneEnd::Completed(_)));
    assert!(!root.join("projects/old").exists(), "a removal ran");
    assert_eq!(files.take(), 3, "prune survey and removal");

    let _ = reconcile(
        &ports,
        &env,
        &homes,
        &mut diagnostics,
        &root,
        &mut |_, _| Ok(()),
    );
    assert_eq!(files.take(), 9, "init");
}
