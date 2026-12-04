//! The state of an installed agent copy against the bytes its agent serializes to.

use std::path::PathBuf;

use super::agents::{file_name, serialize};
use super::agents_dir;
use crate::agent_models::native::NativeAgent;
use crate::files::ReadFiles;

/// How the copy on disk stands against the agent it is a copy of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyStatus {
    /// The file holds exactly the bytes the agent serializes to.
    InSync,
    /// The file holds other bytes, a different layout of the same values included.
    Stale,
    /// No regular file is at the path, or the file cannot be read.
    Missing,
}

/// The installed copies under one root, read through the file port.
pub struct OnDisk<'f> {
    pub files: &'f dyn ReadFiles,
    pub root: PathBuf,
}

impl OnDisk<'_> {
    /// The status of the copy of `native` that `prefix` owns in its harness's agent directory, with symbolic
    /// links followed.
    pub fn status(&self, prefix: &str, native: &NativeAgent) -> CopyStatus {
        let path = self
            .root
            .join(agents_dir(native.vendor))
            .join(file_name(prefix, native));
        if !self.files.is_file(&path) {
            return CopyStatus::Missing;
        }
        match self.files.read(&path) {
            Ok(Some(bytes)) if bytes == serialize(native) => CopyStatus::InSync,
            Ok(Some(_)) => CopyStatus::Stale,
            Ok(None) | Err(_) => CopyStatus::Missing,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;

    use winter_workspace_test_support::{TempTree, set_mode};

    use super::*;
    use crate::agent_models::canonical::parse;
    use crate::agent_models::native::native;
    use crate::agent_models::resolve::resolve;
    use crate::agent_models::tiers::TierTable;
    use crate::agent_models::yaml::read_yaml;
    use crate::config_model::Vendor;
    use crate::files::{OsFiles, WriteFiles};
    use crate::harness::HARNESSES;

    const SOURCE: &str = "---\nname: review\ndescription: Reviews a change\ntools: [Read, Grep]\n---\nRead the diff.\n";

    fn agent(vendor: Vendor) -> NativeAgent {
        let agent = parse(SOURCE, "rev").unwrap();
        let resolution = resolve(&agent, vendor, &TierTable::build(&[]), &[]).unwrap();
        native(&agent, vendor, &resolution).1.unwrap()
    }

    fn copy_path(root: &Path, native: &NativeAgent) -> PathBuf {
        root.join(agents_dir(native.vendor))
            .join(file_name("kit", native))
    }

    fn put(path: &Path, bytes: &[u8]) {
        OsFiles.update(path, &mut |_| Some(bytes.to_vec())).unwrap();
    }

    fn status(root: &Path, native: &NativeAgent) -> CopyStatus {
        let on_disk = OnDisk {
            files: &OsFiles,
            root: root.to_path_buf(),
        };
        on_disk.status("kit", native)
    }

    #[test]
    fn a_copy_written_with_serialize_is_in_sync_for_each_harness() {
        let tree = TempTree::new().unwrap();
        for vendor in HARNESSES {
            let native = agent(vendor);
            put(&copy_path(tree.root(), &native), &serialize(&native));

            assert_eq!(
                status(tree.root(), &native),
                CopyStatus::InSync,
                "{vendor:?}"
            );
        }
        assert!(tree.root().join(".claude/agents/kit-review.md").is_file());
        assert!(tree.root().join(".codex/agents/kit-review.toml").is_file());
        assert!(tree.root().join(".opencode/agent/kit-review.md").is_file());
    }

    #[test]
    fn a_link_to_a_file_of_the_same_bytes_is_in_sync() {
        let tree = TempTree::new().unwrap();
        let native = agent(Vendor::Claude);
        let target = tree.root().join("elsewhere.md");
        put(&target, &serialize(&native));
        let path = copy_path(tree.root(), &native);
        OsFiles.create_dir_all(path.parent().unwrap()).unwrap();
        OsFiles.symlink(&target, &path).unwrap();

        assert_eq!(status(tree.root(), &native), CopyStatus::InSync);
    }

    #[test]
    fn one_changed_byte_is_stale() {
        let tree = TempTree::new().unwrap();
        for vendor in HARNESSES {
            let native = agent(vendor);
            let mut bytes = serialize(&native);
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            put(&copy_path(tree.root(), &native), &bytes);

            assert_eq!(
                status(tree.root(), &native),
                CopyStatus::Stale,
                "{vendor:?}"
            );
        }
    }

    #[test]
    fn the_same_values_in_another_layout_are_stale() {
        let tree = TempTree::new().unwrap();
        let native = agent(Vendor::Claude);
        let written = String::from_utf8(serialize(&native)).unwrap();
        let ours = written
            .strip_prefix("---\n")
            .and_then(|rest| rest.strip_suffix("---\n\nRead the diff.\n"))
            .unwrap();
        let theirs = "name: 'review'\ndescription: 'Reviews a change'\nmodel: 'sonnet'\ntools: [Read, Grep]\n";
        assert_ne!(ours, theirs);
        assert_eq!(read_yaml(ours).unwrap(), read_yaml(theirs).unwrap());
        put(
            &copy_path(tree.root(), &native),
            format!("---\n{theirs}---\n\nRead the diff.\n").as_bytes(),
        );

        assert_eq!(status(tree.root(), &native), CopyStatus::Stale);
    }

    #[test]
    fn an_absent_file_a_directory_and_a_dangling_link_are_missing() {
        let tree = TempTree::new().unwrap();
        let native = agent(Vendor::Claude);
        let path = copy_path(tree.root(), &native);
        assert_eq!(status(tree.root(), &native), CopyStatus::Missing);

        OsFiles.create_dir_all(&path).unwrap();
        assert_eq!(status(tree.root(), &native), CopyStatus::Missing);

        OsFiles.remove_empty_dir(&path).unwrap();
        OsFiles
            .symlink(&tree.root().join("gone.md"), &path)
            .unwrap();
        assert_eq!(status(tree.root(), &native), CopyStatus::Missing);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_missing() {
        let tree = TempTree::new().unwrap();
        let native = agent(Vendor::Claude);
        let path = copy_path(tree.root(), &native);
        put(&path, &serialize(&native));
        set_mode(&path, 0o000);
        if OsFiles.read(&path).is_ok() {
            // Root reads whatever the mode says; the row cannot be set up.
            return;
        }

        assert_eq!(status(tree.root(), &native), CopyStatus::Missing);
    }

    /// Files whose read fails at one path.
    struct Unreadable<'a> {
        at: &'a Path,
    }

    impl ReadFiles for Unreadable<'_> {
        fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
            if path == self.at {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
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
            OsFiles.entries(path)
        }
        fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
            OsFiles.read_link(path)
        }
    }

    #[test]
    fn a_read_that_fails_is_missing_whoever_runs_the_test() {
        let tree = TempTree::new().unwrap();
        let claude = agent(Vendor::Claude);
        let codex = agent(Vendor::Codex);
        let path = copy_path(tree.root(), &claude);
        put(&path, &serialize(&claude));
        put(&copy_path(tree.root(), &codex), &serialize(&codex));
        let on_disk = OnDisk {
            files: &Unreadable { at: &path },
            root: tree.root().to_path_buf(),
        };

        assert_eq!(on_disk.status("kit", &claude), CopyStatus::Missing);
        assert_eq!(on_disk.status("kit", &codex), CopyStatus::InSync);
    }
}
