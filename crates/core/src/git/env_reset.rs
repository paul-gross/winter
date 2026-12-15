//! Local Git operations used by an environment reset.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use super::{GitFailure, Sha, ended, line, run};
use crate::ports::Ports;
use crate::programs::{Call, Exit, Finished, Group, InputAck, Program, Stdin};
use crate::termination::{GitOperation, InternalError};

/// Probe support without entering a repository or reading any object.
pub(crate) fn supports_no_lazy_fetch(ports: &Ports<'_>, root: &Path) -> Result<bool, GitFailure> {
    run(ports.programs, root, &["--no-lazy-fetch", "--version"])
        .map(|result| result.exit == Exit::Code(0))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Publication {
    Main,
    Origin { reference: OsString, oid: Vec<u8> },
}

pub(crate) enum TrackedState {
    Clean,
    Dirty,
    Filter(PathBuf, String),
}

pub(crate) type Tree = BTreeMap<PathBuf, Vec<u8>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tracking {
    remote: Vec<OsString>,
    merge: Vec<OsString>,
}

impl Tracking {
    pub(crate) fn disconnected(&self) -> bool {
        self.remote.is_empty() && self.merge.is_empty()
    }
}

pub(crate) struct Repository<'a> {
    pub ports: &'a Ports<'a>,
    pub repo: &'a str,
    pub path: PathBuf,
    pub env: &'a [(&'a OsStr, &'a OsStr)],
}

impl Repository<'_> {
    fn call(
        &self,
        operation: GitOperation,
        command: &str,
        args: &[&OsStr],
        absent: Option<i32>,
    ) -> Result<Option<Finished>, GitFailure> {
        let args: Vec<_> = std::iter::once(OsStr::new(command))
            .chain(args.iter().copied())
            .collect();
        self.capture(operation, &args, absent, None)
    }

    fn capture(
        &self,
        operation: GitOperation,
        args: &[&OsStr],
        absent: Option<i32>,
        input: Option<(&[u8], Option<InputAck<'_>>)>,
    ) -> Result<Option<Finished>, GitFailure> {
        let name = match operation {
            GitOperation::Reset => "git env reset move",
            GitOperation::UnsetUpstream => super::CONFIG_SPAN,
            _ => "git env reset preflight",
        };
        let mut span = self
            .ports
            .tracer
            .operation(name, &[(super::REPO_ATTRIBUTE, self.repo)]);
        let argv: Vec<_> = [
            "--no-optional-locks",
            "--no-lazy-fetch",
            "--no-replace-objects",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ]
        .map(OsStr::new)
        .into_iter()
        .chain(args.iter().copied())
        .collect();
        let call = Call {
            program: Program::Git,
            args: &argv,
            cwd: &self.path,
            timeout: None,
            env: self.env,
            remove: &[OsStr::new("GIT_CONFIG")],
            stdin: Stdin::Null,
            group: Group::Inherit,
            interrupts: None,
        };
        let finished = if let Some((bytes, ack)) = input {
            self.ports.programs.run_input(&call, bytes, ack)
        } else {
            self.ports.programs.run(&call)
        }
        .map_err(|error| GitFailure::Internal(Box::new(InternalError::unexpected(error))))?;
        if absent.is_some_and(|code| finished.exit == Exit::Code(code)) {
            return Ok(None);
        }
        ended(
            finished, self.repo, &self.path, operation, &argv, &mut *span,
        )
        .map(Some)
    }

    fn output(
        &self,
        operation: GitOperation,
        command: &'static str,
        args: &[&str],
    ) -> Result<Vec<u8>, GitFailure> {
        let args: Vec<_> = args.iter().map(OsStr::new).collect();
        self.call(operation, command, &args, None)
            .map(|finished| finished.map_or_else(Vec::new, |finished| finished.stdout))
    }

    pub(crate) fn location(&self, option: &str) -> Result<PathBuf, GitFailure> {
        self.output(
            GitOperation::Toplevel,
            "rev-parse",
            &["--path-format=absolute", option],
        )
        .map(|stdout| PathBuf::from(line(stdout)))
    }

    pub(crate) fn symbolic(&self, reference: &str) -> Result<Option<OsString>, GitFailure> {
        self.symbolic_os(OsStr::new(reference))
    }

    fn symbolic_os(&self, reference: &OsStr) -> Result<Option<OsString>, GitFailure> {
        self.call(
            GitOperation::TrackingRead,
            "symbolic-ref",
            &[OsStr::new("--quiet"), OsStr::new("--no-recurse"), reference],
            Some(1),
        )
        .map(|finished| finished.map(|finished| line(finished.stdout)))
    }

    pub(crate) fn tip(&self, reference: &str) -> Result<Sha, GitFailure> {
        let id = self.output(
            GitOperation::Head,
            "show-ref",
            &["--verify", "--hash", reference],
        )?;
        Ok(line(id).to_string_lossy().into_owned())
    }

    pub(crate) fn is_commit(&self, id: &str) -> Result<bool, GitFailure> {
        self.output(GitOperation::Head, "cat-file", &["-t", id])
            .map(|kind| kind == b"commit\n")
    }

    pub(crate) fn head(&self) -> Result<Sha, GitFailure> {
        self.output(GitOperation::Head, "rev-parse", &["--verify", "HEAD"])
            .map(|output| line(output).to_string_lossy().into_owned())
    }

    /// Only this worktree may hold the branch.
    pub(crate) fn holds_branch(&self, branch: &str) -> Result<bool, GitFailure> {
        let output = self.output(
            GitOperation::WorktreeList,
            "worktree",
            &["list", "--porcelain", "-z"],
        )?;
        let branch = format!("branch {branch}");
        let mut path = None;
        let mut holders = output.split(|byte| *byte == 0).filter_map(|entry| {
            if let Some(name) = entry.strip_prefix(b"worktree ") {
                path = Some(name);
            } else if entry.is_empty() {
                path = None;
            } else if entry == branch.as_bytes() {
                return Some(path);
            }
            None
        });
        Ok(
            holders.next() == Some(Some(self.path.as_os_str().as_bytes()))
                && holders.next().is_none(),
        )
    }

    /// A single ref containing the old tip also contains every commit reachable from it.
    pub(crate) fn publication(
        &self,
        old: &str,
        new: &str,
    ) -> Result<Option<Publication>, GitFailure> {
        if old == new
            || self
                .call(
                    GitOperation::AbandonmentProbe,
                    "merge-base",
                    &["--is-ancestor", old, new].map(OsStr::new),
                    Some(1),
                )?
                .is_some()
        {
            return Ok(Some(Publication::Main));
        }
        let refs = self.output(
            GitOperation::AbandonmentProbe,
            "for-each-ref",
            &[
                "--contains",
                old,
                "--format=%(refname)%00%(objectname)%00%(symref)",
                "refs/remotes/origin/",
            ],
        )?;
        // A symbolic tracking ref could point to a local branch; it is no evidence of publication.
        Ok(refs.split(|byte| *byte == b'\n').find_map(|entry| {
            let mut fields = entry.split(|byte| *byte == 0);
            let reference = fields.next()?;
            let oid = fields.next()?;
            fields.next()?.is_empty().then(|| Publication::Origin {
                reference: OsString::from_vec(reference.to_vec()),
                oid: oid.to_vec(),
            })
        }))
    }

    pub(crate) fn tracked_state(&self) -> Result<TrackedState, GitFailure> {
        let index = self.output(
            GitOperation::TrackedStatus,
            "ls-files",
            &["-v", "--stage", "-z"],
        )?;
        let mut submodules = Vec::new();
        let mut paths = Vec::new();
        for entry in nul_fields(&index) {
            let mut fields = entry.splitn(2, |byte| *byte == b'\t');
            let Some((metadata, path)) = fields.next().zip(fields.next()) else {
                return Ok(TrackedState::Dirty);
            };
            // Assume-unchanged and skip-worktree can hide edits from Git's cleanliness checks.
            if !metadata.starts_with(b"H ") || !metadata.ends_with(b" 0") {
                return Ok(TrackedState::Dirty);
            }
            if metadata.starts_with(b"H 160000 ") {
                submodules.push(PathBuf::from(OsString::from_vec(path.to_vec())));
            } else {
                paths.extend_from_slice(path);
                paths.push(0);
            }
        }
        let drivers = self.filter_drivers()?;
        if let Some(state) = self.check_filters(&paths, &drivers, None)? {
            return Ok(state);
        }

        // Prevent a newly activated known driver from starting during this check. Git's internal
        // conversions (e.g. CRLF and working-tree-encoding) still run as usual.
        let settings: Vec<_> = drivers
            .iter()
            .flat_map(|driver| {
                [b".clean=".as_slice(), b".process=", b".required=true"].map(|suffix| {
                    OsString::from_vec([b"filter.", driver.as_slice(), suffix].concat())
                })
            })
            .collect();
        let mut args = Vec::new();
        for setting in &settings {
            args.extend([OsStr::new("-c"), setting]);
        }
        args.extend(
            [
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=no",
                "--ignore-submodules=dirty",
                "--no-renames",
            ]
            .map(OsStr::new),
        );
        let status = self.capture(GitOperation::TrackedStatus, &args, None, None)?;
        if status.is_none_or(|status| !status.stdout.is_empty()) {
            return Ok(TrackedState::Dirty);
        }
        // A recursive Git status would bypass the filter check in initialized submodules.
        for path in submodules {
            let path = self.path.join(path);
            let files = self.ports.files;
            if files.missing(&path.join(".git")) {
                continue;
            }
            let submodule = Self { path, ..*self };
            if files.resolve(&submodule.path) != submodule.path
                || submodule.location("--show-toplevel")? != submodule.path
            {
                return Ok(TrackedState::Dirty);
            }
            match submodule.tracked_state()? {
                TrackedState::Clean => {}
                changed => return Ok(changed),
            }
        }
        Ok(TrackedState::Clean)
    }

    fn filter_drivers(&self) -> Result<BTreeSet<Vec<u8>>, GitFailure> {
        let config = self.call(
            GitOperation::TrackedStatus,
            "config",
            &[
                "--null",
                "--get-regexp",
                r"^filter\..*\.(clean|smudge|process|required)$",
            ]
            .map(OsStr::new),
            Some(1),
        )?;
        Ok(config.map_or_else(BTreeSet::new, |config| {
            nul_fields(&config.stdout)
                .filter_map(filter_driver)
                .map(<[u8]>::to_vec)
                .collect()
        }))
    }

    fn check_filters(
        &self,
        paths: &[u8],
        drivers: &BTreeSet<Vec<u8>>,
        source: Option<&str>,
    ) -> Result<Option<TrackedState>, GitFailure> {
        if drivers.is_empty() || paths.is_empty() {
            return Ok(None);
        }
        let mut args = ["check-attr", "-z", "--stdin"].map(OsStr::new).to_vec();
        if let Some(source) = source {
            args.extend(["--source", source].map(OsStr::new));
        }
        args.push(OsStr::new("filter"));
        let result = self.capture(
            GitOperation::TrackedStatus,
            &args,
            None,
            Some((paths, None)),
        )?;
        Ok(result.map_or(Some(TrackedState::Dirty), |attrs| {
            used_filter(paths, &attrs.stdout, drivers)
        }))
    }

    pub(crate) fn checkout_filters(
        &self,
        paths: &Tree,
        target: &str,
    ) -> Result<TrackedState, GitFailure> {
        let drivers = self.filter_drivers()?;
        if drivers.is_empty() {
            return Ok(TrackedState::Clean);
        }
        let mut names = Vec::new();
        for (name, entry) in paths {
            if !entry.starts_with(b"160000 ") {
                names.extend_from_slice(name.as_os_str().as_bytes());
                names.push(0);
            }
        }
        // Checkout switches attribute sources and can also encounter untracked working-tree attributes.
        for source in [Some(target), None] {
            if let Some(state) = self.check_filters(&names, &drivers, source)? {
                return Ok(state);
            }
        }
        Ok(TrackedState::Clean)
    }

    /// Tracked leaves and their modes, including gitlinks, with every path byte kept.
    pub(crate) fn tree(&self, id: &str) -> Result<Tree, GitFailure> {
        let tree = self.output(GitOperation::UntrackedProbe, "ls-tree", &["-r", "-z", id])?;
        Ok(tree
            .split(|byte| *byte == 0)
            .filter_map(|entry| {
                let mut fields = entry.splitn(2, |byte| *byte == b'\t');
                let metadata = fields.next()?;
                let path = fields.next()?;
                Some((
                    PathBuf::from(OsString::from_vec(path.to_vec())),
                    metadata.to_vec(),
                ))
            })
            .collect())
    }

    /// Check each distinct target blob, including symlinks' contents. Gitlinks are repository pointers,
    /// and their objects normally do not exist in this repository.
    pub(crate) fn unavailable_blob(&self, tree: &Tree) -> Result<Option<PathBuf>, GitFailure> {
        let mut blobs = BTreeMap::new();
        for (path, metadata) in tree {
            if metadata.starts_with(b"160000 ") {
                continue;
            }
            let Some(oid) = metadata.rsplit(|byte| *byte == b' ').next().filter(|oid| {
                matches!(oid.len(), 40 | 64) && oid.iter().all(u8::is_ascii_hexdigit)
            }) else {
                return Ok(Some(path.clone()));
            };
            blobs.entry(oid).or_insert(path);
        }
        if blobs.is_empty() {
            return Ok(None);
        }
        let mut request = Vec::new();
        for oid in blobs.keys() {
            request.extend_from_slice(oid);
            request.push(b'\n');
        }
        let checked = self.capture(
            GitOperation::UntrackedProbe,
            &["cat-file", "--batch-check=%(objectname) %(objecttype)"].map(OsStr::new),
            None,
            Some((&request, None)),
        )?;
        let mut answers = checked
            .as_ref()
            .into_iter()
            .flat_map(|checked| checked.stdout.split(|byte| *byte == b'\n'));
        for (oid, path) in blobs {
            if !answers
                .next()
                .is_some_and(|answer| answer.strip_suffix(b" blob") == Some(oid))
            {
                return Ok(Some(path.clone()));
            }
        }
        Ok(None)
    }

    /// Invoked with a private Git directory and the real index and worktree. Checkout can use its
    /// collision-refusing two-tree move while the registered worktree's HEAD stays on the branch.
    pub(crate) fn move_tree(&self, new: &str) -> Result<(), GitFailure> {
        self.output(
            GitOperation::Reset,
            "checkout",
            &[
                "--quiet",
                "--no-overwrite-ignore",
                "--no-recurse-submodules",
                "--detach",
                new,
            ],
        )
        .map(drop)
    }

    pub(crate) fn effective_config(&self) -> Result<Vec<u8>, GitFailure> {
        self.output(GitOperation::Config, "config", &["--null", "--list"])
    }

    pub(crate) fn init_private_head(&self, old: &str) -> Result<(), GitFailure> {
        self.output(
            GitOperation::Head,
            "update-ref",
            &["--no-deref", "HEAD", old],
        )
        .map(drop)
    }

    pub(crate) fn is_reftable(&self) -> Result<bool, GitFailure> {
        self.output(GitOperation::Head, "rev-parse", &["--show-ref-format"])
            .map(|format| format == b"reftable\n")
    }

    /// Lock the branch, the cached target and any extra publication witness in the same Git transaction.
    /// Git's OID checks can also succeed for symrefs and cannot tell who has checked out a branch.
    /// Check both with the transaction prepared, before allowing Git to commit.
    pub(crate) fn move_ref(
        &self,
        reference: &str,
        old: &str,
        target: &str,
        new: &str,
        publication: &Publication,
    ) -> Result<bool, GitFailure> {
        let mut request = b"start\0".to_vec();
        append_verification(&mut request, target.as_bytes(), new.as_bytes());
        let mut direct = vec![OsStr::new(reference), OsStr::new(target)];
        if let Publication::Origin { reference, oid } = publication {
            append_verification(&mut request, reference.as_bytes(), oid);
            direct.push(reference);
        }
        // Ask Git to lock and update through HEAD, so both the working tree's HEAD and its
        // referent are locked. Confirm the symbolic target during the prepared transaction.
        request.extend_from_slice(format!("update HEAD\0{new}\0{old}\0prepare\0").as_bytes());
        let checked = Cell::new(None);
        let confirm = || -> &'static [u8] {
            let direct = direct.iter().try_fold(true, |all, reference| {
                self.symbolic_os(reference)
                    .map(|symbolic| all && symbolic.is_none())
            });
            let answer = direct.and_then(|direct| {
                if direct && self.symbolic("HEAD")?.as_deref() == Some(OsStr::new(reference)) {
                    self.holds_branch(reference)
                } else {
                    Ok(false)
                }
            });
            let commit = matches!(answer, Ok(true));
            checked.set(Some(answer));
            if commit { b"commit\0" } else { b"abort\0" }
        };
        let finished = self.capture(
            GitOperation::Reset,
            &["update-ref", "--stdin", "-z", "-m", "winter env reset"].map(OsStr::new),
            None,
            Some((&request, Some((b"prepare: ok\n", &confirm)))),
        )?;
        Ok(checked.into_inner().transpose()?.unwrap_or(false)
            && finished.is_some_and(|result| result.stdout.ends_with(b"commit: ok\n")))
    }

    /// Compare the effective tracking keys against the local config file we can actually update.
    pub(crate) fn tracking(&self, branch: &str, local: bool) -> Result<Tracking, GitFailure> {
        let read = |suffix| {
            let key = super::branch_key(OsStr::new(branch), suffix);
            let mut args = vec![OsStr::new("--null")];
            if local {
                args.extend(["--local", "--no-includes"].map(OsStr::new));
            }
            args.extend([OsStr::new("--get-all"), &key]);
            self.call(GitOperation::UpstreamProbe, "config", &args, Some(1))
                .map(|finished| {
                    finished.map_or_else(Vec::new, |finished| {
                        finished
                            .stdout
                            .strip_suffix(&[0])
                            .into_iter()
                            .flat_map(|values| values.split(|byte| *byte == 0))
                            .map(|value| OsString::from_vec(value.to_vec()))
                            .collect()
                    })
                })
        };
        Ok(Tracking {
            remote: read("remote")?,
            merge: read("merge")?,
        })
    }

    /// Remove only the exact values inspected; leave other configuration and newly changed values alone.
    pub(crate) fn disconnect(&self, branch: &str, tracking: &Tracking) -> Result<(), GitFailure> {
        for (suffix, values) in [("merge", &tracking.merge), ("remote", &tracking.remote)] {
            let key = super::branch_key(OsStr::new(branch), suffix);
            let unique: BTreeSet<_> = values.iter().collect();
            for value in unique {
                let mut args = ["--local", "--no-includes", "--fixed-value", "--unset-all"]
                    .map(OsStr::new)
                    .to_vec();
                args.extend([key.as_os_str(), value.as_os_str()]);
                self.call(GitOperation::UnsetUpstream, "config", &args, None)?;
            }
        }
        Ok(())
    }
}

fn append_verification(request: &mut Vec<u8>, reference: &[u8], oid: &[u8]) {
    request.extend_from_slice(b"option no-deref\0verify ");
    request.extend_from_slice(reference);
    request.push(0);
    request.extend_from_slice(oid);
    request.push(0);
}

fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .strip_suffix(b"\0")
        .into_iter()
        .flat_map(|bytes| bytes.split(|byte| *byte == 0))
}

fn filter_driver(entry: &[u8]) -> Option<&[u8]> {
    let key = entry
        .split(|byte| *byte == b'\n')
        .next()?
        .strip_prefix(b"filter.")?;
    let split = key.iter().rposition(|byte| *byte == b'.')?;
    Some(&key[..split])
}

fn used_filter(paths: &[u8], output: &[u8], drivers: &BTreeSet<Vec<u8>>) -> Option<TrackedState> {
    let mut attrs = nul_fields(output);
    for expected in nul_fields(paths) {
        let (Some(path), Some(b"filter"), Some(driver)) =
            (attrs.next(), attrs.next(), attrs.next())
        else {
            return Some(TrackedState::Dirty);
        };
        if path != expected {
            return Some(TrackedState::Dirty);
        }
        // Git also uses these spellings for unset, set and unspecified attributes. Refusing a driver
        // named literally like one of them is safer than guessing which form Git printed.
        if drivers.contains(driver) {
            return Some(TrackedState::Filter(
                PathBuf::from(OsString::from_vec(path.to_vec())),
                String::from_utf8_lossy(driver).into_owned(),
            ));
        }
    }
    attrs.next().map(|_| TrackedState::Dirty)
}
