//! The `promotion` check of a stable tag: its source is the latest official candidate's but for the version, and that
//! candidate was published and verified.
//!
//! The latest candidate is the highest one tagged or released, whatever became of it, so that a failed one is never
//! passed over for an older success.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};

use semver::Version;
use toml::de::{DeTable, DeValue};

use super::{Release, gh, parse_tag};

/// The files that hold the version, the only ones a promotion changes.
const MANIFEST: &str = "Cargo.toml";
const LOCKFILE: &str = "Cargo.lock";

/// The members of a run record that the check reads.
const RUN: &str = ".workflow_runs[] | {id, repository: .repository.full_name, event, head_branch, head_sha, status, conclusion}";

/// The stable tag under judgement and the checkout it was pushed from.
pub(super) struct Stable<'a> {
    pub(super) root: &'a Path,
    /// The official repository, in lower case.
    pub(super) repository: &'a str,
    pub(super) tag: &'a str,
    pub(super) version: &'a Version,
    /// The names of the workspace's packages.
    pub(super) members: BTreeSet<&'a str>,
}

/// A candidate tag and the commit it peels to.
struct Candidate {
    tag: String,
    version: Version,
    commit: String,
}

impl Stable<'_> {
    /// Every reason the tag promotes no verified candidate.
    pub(super) fn failures(&self, releases: &Result<Vec<Release>, String>) -> Vec<String> {
        let releases = match releases {
            Ok(releases) => releases,
            Err(e) => {
                return vec![format!(
                    "cannot tell the candidates {} has released: {e}",
                    self.repository
                )];
            }
        };
        let candidate = match self.latest_candidate(releases) {
            Ok(candidate) => candidate,
            Err(e) => return vec![e],
        };
        let mut failures = Vec::new();
        failures.extend(self.published(&candidate, releases).err());
        failures.extend(self.verified(&candidate).err());
        match self.source_changes(&candidate) {
            Ok(changes) => failures.extend(changes),
            Err(e) => failures.push(e),
        }
        failures
    }

    /// The candidate of this version with the highest number among the tags and the releases.
    fn latest_candidate(&self, releases: &[Release]) -> Result<Candidate, String> {
        let tags = self.git(&["for-each-ref", "--format=%(refname:strip=2)", "refs/tags/"])?;
        let tags = String::from_utf8_lossy(&tags);
        let (version, tag) = tags
            .lines()
            .chain(releases.iter().map(|release| release.tag.as_str()))
            .filter_map(|tag| Some((parse_tag(tag)?, tag)))
            .filter(|(version, _)| {
                !version.pre.is_empty()
                    && (version.major, version.minor, version.patch)
                        == (self.version.major, self.version.minor, self.version.patch)
            })
            .max()
            .ok_or_else(|| format!("{} has no candidate {}-rc.N", self.repository, self.tag))?;
        Ok(Candidate {
            tag: tag.to_owned(),
            commit: self.commit(&format!("refs/tags/{tag}"))?,
            version,
        })
    }

    /// The candidate's release is out, and is a prerelease.
    fn published(&self, candidate: &Candidate, releases: &[Release]) -> Result<(), String> {
        let mut records = releases
            .iter()
            .filter(|release| release.tag == candidate.tag)
            .peekable();
        if records.peek().is_none() {
            return Err(format!(
                "{} has no release of {}, its latest candidate",
                self.repository, candidate.tag
            ));
        }
        if records.any(|release| release.draft != Some(false) || release.prerelease != Some(true)) {
            return Err(format!("{} is not a published prerelease", candidate.tag));
        }
        Ok(())
    }

    /// The release workflow ran for the candidate, and each of its runs is a success at the candidate's commit, so that
    /// no success hides a failed run or a tag that moved.
    fn verified(&self, candidate: &Candidate) -> Result<(), String> {
        let Candidate { tag, commit, .. } = candidate;
        let runs = gh(
            RUN,
            &format!(
                "repos/{}/actions/workflows/release.yml/runs?event=push&branch={tag}&per_page=100",
                self.repository
            ),
        )
        .map_err(|e| format!("cannot tell whether release.yml verified {tag}: {e}"))?;
        if runs.is_empty() {
            return Err(format!(
                "{} has no release.yml run for {tag}",
                self.repository
            ));
        }
        for run in &runs {
            let ours = run["repository"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(self.repository));
            let expected = [
                ("event", "push"),
                ("head_branch", tag),
                ("head_sha", commit),
                ("status", "completed"),
                ("conclusion", "success"),
            ];
            let wrong = (!ours)
                .then_some(("repository", self.repository))
                .or_else(|| {
                    expected
                        .into_iter()
                        .find(|(key, value)| run[*key].as_str() != Some(*value))
                });
            if let Some((key, value)) = wrong {
                return Err(format!(
                    "release.yml run {} for {tag} has {key} {}, not {value}",
                    run["id"], run[key]
                ));
            }
        }
        Ok(())
    }

    /// What the tag's tree changes from the candidate's besides the version. A file's content and its mode both count.
    fn source_changes(&self, candidate: &Candidate) -> Result<Vec<String>, String> {
        let stable = self.commit(&format!("refs/tags/{}", self.tag))?;
        // The other checks read the checkout, so it has to be what the tag names.
        let head = self.commit("HEAD")?;
        if head != stable {
            return Err(format!(
                "the checkout is at {head}, but {} is {stable}",
                self.tag
            ));
        }
        let changed = self.git(&[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            "--ignore-submodules=none",
            &candidate.commit,
            &stable,
        ])?;
        let mut changes = Vec::new();
        let mut fields = changed.split(|byte| *byte == 0);
        // Each change is `:<mode> <mode> <object> <object> <status>` and then its path.
        while let (Some(change), Some(path)) = (fields.next(), fields.next()) {
            let (change, path) = (
                String::from_utf8_lossy(change),
                String::from_utf8_lossy(path),
            );
            let modes: Vec<&str> = change.trim_start_matches(':').split(' ').take(2).collect();
            let versioned = path == MANIFEST || path == LOCKFILE;
            if !versioned || modes[0] != modes[1] {
                changes.push(format!(
                    "{path} changed between {} and {}",
                    candidate.tag, self.tag
                ));
            }
        }
        for (file, versions) in [
            (
                MANIFEST,
                manifest_versions as fn(&DeValue, &BTreeSet<&str>) -> _,
            ),
            (LOCKFILE, locked_versions),
        ] {
            let before = self.text(&candidate.commit, file)?;
            let document = DeTable::parse(&before)
                .map_err(|e| format!("cannot read {file} of {}: {e}", candidate.tag))?;
            let found = versions(&DeValue::Table(document.into_inner()), &self.members);
            let promoted = with_version(&before, found, &candidate.version, self.version);
            if promoted != self.text(&stable, file)? {
                changes.push(format!(
                    "{file} of {} is not that of {} with the version alone changed",
                    self.tag, candidate.tag
                ));
            }
        }
        Ok(changes)
    }

    fn commit(&self, revision: &str) -> Result<String, String> {
        let commit = format!("{revision}^{{commit}}");
        let id = self.git(&["rev-parse", "--verify", "--end-of-options", &commit])?;
        Ok(String::from_utf8_lossy(&id).trim().to_owned())
    }

    fn text(&self, commit: &str, file: &str) -> Result<String, String> {
        String::from_utf8(self.git(&["cat-file", "blob", &format!("{commit}:{file}")])?)
            .map_err(|e| format!("cannot read {file} of {commit}: {e}"))
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let output = Command::new("git")
            .current_dir(self.root)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "git {}: {}: {}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(output.stdout)
    }
}

/// Where a workspace manifest writes the version its packages inherit.
fn manifest_versions(manifest: &DeValue, _: &BTreeSet<&str>) -> Vec<Range<usize>> {
    manifest
        .get("workspace")
        .and_then(|workspace| workspace.as_ref().get("package")?.as_ref().get("version"))
        .map(|version| version.span())
        .into_iter()
        .collect()
}

/// Where a lockfile writes the version of each package in `members`. A package from elsewhere has a source.
fn locked_versions(lockfile: &DeValue, members: &BTreeSet<&str>) -> Vec<Range<usize>> {
    lockfile
        .get("package")
        .and_then(|packages| packages.as_ref().as_array())
        .into_iter()
        .flat_map(|packages| packages.iter())
        .map(|package| package.as_ref())
        .filter(|package| {
            package.get("source").is_none()
                && package
                    .get("name")
                    .and_then(|name| name.as_ref().as_str())
                    .is_some_and(|name| members.contains(name))
        })
        .filter_map(|package| Some(package.get("version")?.span()))
        .collect()
}

/// `text` with the version string `to` at each of the ascending `spans` that holds `from`, and every other byte as it
/// was.
fn with_version(text: &str, spans: Vec<Range<usize>>, from: &Version, to: &Version) -> String {
    let from = format!("\"{from}\"");
    let mut text = text.to_owned();
    for span in spans.into_iter().rev() {
        if text[span.clone()] == from {
            text.replace_range(span, &format!("\"{to}\""));
        }
    }
    text
}
