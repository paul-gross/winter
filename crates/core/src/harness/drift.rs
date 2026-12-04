//! Read-only inspection of the projected skills: what each harness holds against what `ws init` would leave.
//!
//! Source selection, naming, the transform, and the hash are those of the skill install, so "in sync" means
//! what an install leaves. Nothing here writes, runs a hook, or changes configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::agent_models::canonical::KnownAgent;
use crate::agent_models::native::{AgentError, native};
use crate::agent_models::resolve::resolve;
use crate::agent_models::tiers::TierTable;
use crate::config_model::{AdoptExtensions, Vendor, Workspace};
use crate::extensions::{Contribution, ExtensionSet, adopts, load_manifest};
use crate::files::ReadFiles;
use crate::harness::agents::{file_name, suffix};
use crate::harness::copies::{CopyStatus, OnDisk};
use crate::harness::skill_copy::{TreeHashError, hash};
use crate::harness::skills::{SourceSkill, skill_entries, skills_root, source_skills};
use crate::harness::{HARNESSES, Install, agents_dir, install, owned, skills_dir};

/// The projected agent copies of one harness and any failures to render them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDrift {
    pub vendor: Vendor,
    pub expected: usize,
    pub issues: Vec<AgentIssue>,
    pub failures: Vec<(String, AgentError)>,
}

/// One installed agent copy that differs from its canonical source.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentIssue {
    #[error("orphaned copy: {0} (no live canonical source)")]
    Orphaned(String),
    #[error("missing copy: {0} (read error)")]
    Unreadable(String),
    #[error("stale copy: {0} (transform mismatch)")]
    Stale(String),
    #[error("missing copy: {0} (canonical source exists, copy absent)")]
    Missing(String),
}

/// Whose skills a [`SkillDrift`] covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillScope {
    Workspace,
    Extensions,
}

/// What one harness holds of one scope, against what it should.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDrift {
    pub vendor: Vendor,
    pub scope: SkillScope,
    /// How many skills the sources call for.
    pub expected: usize,
    pub issues: Vec<SkillIssue>,
}

/// One way an installed skill differs from its source; each carries the installed name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkillIssue {
    #[error("missing: {0} (source exists, not projected)")]
    Missing(String),
    #[error("orphaned: {0} (no live source)")]
    Orphaned(String),
    #[error("broken: {0} (expected symlink, found non-symlink)")]
    NotLink(String),
    #[error("broken symlink: {0} (target missing)")]
    Dangling(String),
    #[error("broken: {0} (source SKILL.md missing)")]
    SourceGone(String),
    #[error("missing copy: {0}")]
    CopyMissing(String),
    #[error("stale copy: {0} (content hash mismatch)")]
    CopyStale(String),
}

/// A failure of the inspection that leaves one source or entry without an answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DriftError {
    /// `skills_dir` of the extension is not a string: it contributes nothing.
    #[error("skills_dir of extension {extension} is not a string")]
    SkillsDirType { extension: String },
    /// A `SKILL.md` the copy hash reads as text is not UTF-8.
    #[error("{} is not UTF-8", path.display())]
    SkillNotUtf8 { path: PathBuf },
    /// A file or directory of either tree could not be listed or read.
    #[error("cannot read {}", path.display())]
    SkillUnreadable { path: PathBuf },
    /// A candidate canonical agent source is not UTF-8.
    #[error("extension {extension}: {} is not UTF-8", path.display())]
    AgentNotUtf8 { extension: String, path: PathBuf },
}

/// Compare known canonical agents with each harness's installed copies without writing anything.
pub fn agent_drift(
    files: &dyn ReadFiles,
    workspace: &Workspace,
    set: &ExtensionSet,
    known: &[KnownAgent],
) -> Vec<AgentDrift> {
    let config = &workspace.config;
    if config.adopt_extensions == AdoptExtensions::None {
        return Vec::new();
    }
    let prefixes: Vec<_> = set
        .extensions
        .iter()
        .filter(|extension| adopts(config.adopt_extensions, extension, Contribution::Agents))
        .filter_map(|extension| load_manifest(files, extension, extension.manifest).ok())
        .map(|manifest| format!("{}-", manifest.prefix))
        .collect();
    let tiers = TierTable::build(&config.model_tiers);
    let disk = OnDisk {
        files,
        root: workspace.root.clone(),
    };
    HARNESSES
        .iter()
        .map(|&vendor| {
            let mut expected = BTreeMap::new();
            let mut failures = Vec::new();
            for k in known {
                let name = format!("{}-{}{}", k.prefix, k.agent.name, suffix(vendor));
                let result = resolve(&k.agent, vendor, &tiers, &config.agent_model_overrides)
                    .map_err(AgentError::from)
                    .and_then(|resolution| native(&k.agent, vendor, &resolution).1);
                match result {
                    Ok(native) => {
                        expected.insert(
                            file_name(&k.prefix, &native),
                            disk.status(&k.prefix, &native),
                        );
                    }
                    Err(error) => failures.push((name, error)),
                }
            }
            failures.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.to_string().cmp(&b.1.to_string()))
            });
            let failed: BTreeSet<_> = failures.iter().map(|(name, _)| name.as_str()).collect();
            let dir = workspace.root.join(agents_dir(vendor));
            let actual: BTreeSet<String> = files
                .entries(&dir)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|entry| entry.into_string().ok())
                .filter(|name| prefixes.iter().any(|prefix| name.starts_with(prefix)))
                .filter(|name| files.is_file(&dir.join(name)))
                .collect();
            let mut issues = Vec::new();
            for name in &actual {
                if failed.contains(name.as_str()) {
                    continue;
                }
                match expected.get(name) {
                    None => issues.push(AgentIssue::Orphaned(name.clone())),
                    Some(CopyStatus::Missing) => issues.push(AgentIssue::Unreadable(name.clone())),
                    Some(CopyStatus::Stale) => issues.push(AgentIssue::Stale(name.clone())),
                    Some(CopyStatus::InSync) => {}
                }
            }
            for name in expected.keys().filter(|name| !actual.contains(*name)) {
                issues.push(AgentIssue::Missing(name.clone()));
            }
            AgentDrift {
                vendor,
                expected: expected.len(),
                issues,
                failures,
            }
        })
        .collect()
}

/// The drift of the skills of the workspace and, unless `adopt_extensions` is `none`, of its extensions, on each
/// harness: the workspace scope of the three harnesses, then the extension scope of the three. It reads through
/// `files` alone.
pub fn skill_drift(
    files: &dyn ReadFiles,
    workspace: &Workspace,
    set: &ExtensionSet,
) -> (Vec<SkillDrift>, Vec<DriftError>) {
    let mut errors = Vec::new();
    let config = &workspace.config;
    let own = source_skills(
        files,
        &workspace.root.join(&config.skills_dir),
        &config.prefix,
    )
    .unwrap_or_default();
    let mut drifts: Vec<SkillDrift> = HARNESSES
        .iter()
        .map(|&vendor| {
            let dir = workspace.root.join(skills_dir(vendor));
            let actual = actual(files, &dir, |name| owned(name, &config.prefix));
            inspect(
                files,
                vendor,
                SkillScope::Workspace,
                &dir,
                &own,
                &actual,
                Order::WorkspaceFirst,
                &mut errors,
            )
        })
        .collect();
    if config.adopt_extensions == AdoptExtensions::None {
        return (drifts, errors);
    }

    let mut prefixes = Vec::new();
    let mut theirs: Vec<SourceSkill> = Vec::new();
    for extension in &set.extensions {
        if !adopts(config.adopt_extensions, extension, Contribution::Skills) {
            continue;
        }
        let Ok(manifest) = load_manifest(files, extension, extension.manifest) else {
            continue;
        };
        let root = match skills_root(files, &extension.source, manifest.skills_dir.as_ref()) {
            Ok(root) => root,
            Err(_) => {
                errors.push(DriftError::SkillsDirType {
                    extension: extension.name.clone(),
                });
                continue;
            }
        };
        prefixes.push(manifest.prefix.clone());
        let Some(root) = root else { continue };
        let Ok(entries) = skill_entries(files, &root) else {
            continue;
        };
        theirs.extend(entries.into_iter().map(|(name, dir)| SourceSkill {
            dir,
            installed: format!("{}-{name}", manifest.prefix),
        }));
    }
    for &vendor in &HARNESSES {
        let dir = workspace.root.join(skills_dir(vendor));
        let actual = actual(files, &dir, |name| {
            name.contains('-')
                && (prefixes.is_empty()
                    || prefixes
                        .iter()
                        .any(|prefix| name.starts_with(&format!("{prefix}-"))))
        });
        drifts.push(inspect(
            files,
            vendor,
            SkillScope::Extensions,
            &dir,
            &theirs,
            &actual,
            Order::ActualFirst,
            &mut errors,
        ));
    }
    (drifts, errors)
}

/// Which group of issues a scope reports first.
#[derive(Clone, Copy)]
enum Order {
    /// Per expected name, then the orphans.
    WorkspaceFirst,
    /// Per actual name, then the missing.
    ActualFirst,
}

/// The names in `dir` that `wanted` accepts and that are a link or a directory, links followed, with no
/// staging name. A directory that cannot be listed has none.
fn actual(files: &dyn ReadFiles, dir: &Path, wanted: impl Fn(&str) -> bool) -> BTreeSet<String> {
    let Ok(entries) = files.entries(dir) else {
        return BTreeSet::new();
    };
    entries
        .into_iter()
        .filter_map(|entry| entry.into_string().ok())
        .filter(|name| !name.contains(".winter-staging-") && wanted(name))
        .filter(|name| {
            let path = dir.join(name);
            matches!(files.read_link(&path), Ok(Some(_))) || files.is_dir(&path)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn inspect(
    files: &dyn ReadFiles,
    vendor: Vendor,
    scope: SkillScope,
    dir: &Path,
    expected: &[SourceSkill],
    actual: &BTreeSet<String>,
    order: Order,
    errors: &mut Vec<DriftError>,
) -> SkillDrift {
    let sources: BTreeMap<&str, &SourceSkill> = expected
        .iter()
        .map(|skill| (skill.installed.as_str(), skill))
        .collect();
    let mut check = |name: &str, source: &SourceSkill, issues: &mut Vec<SkillIssue>| {
        if let Some(issue) = check(files, vendor, dir, name, source, errors) {
            issues.push(issue);
        }
    };
    let mut issues = Vec::new();
    match order {
        Order::WorkspaceFirst => {
            for (&name, &source) in &sources {
                if actual.contains(name) {
                    check(name, source, &mut issues);
                } else {
                    issues.push(SkillIssue::Missing(name.to_owned()));
                }
            }
            for name in actual.iter().filter(|n| !sources.contains_key(n.as_str())) {
                issues.push(SkillIssue::Orphaned(name.clone()));
            }
        }
        Order::ActualFirst => {
            for name in actual {
                match sources.get(name.as_str()) {
                    Some(&source) => check(name, source, &mut issues),
                    None => issues.push(SkillIssue::Orphaned(name.clone())),
                }
            }
            for &name in sources.keys().filter(|n| !actual.contains(**n)) {
                issues.push(SkillIssue::Missing(name.to_owned()));
            }
        }
    }
    SkillDrift {
        vendor,
        scope,
        expected: sources.len(),
        issues,
    }
}

/// The issue of one installed entry that has a source, if it has one.
fn check(
    files: &dyn ReadFiles,
    vendor: Vendor,
    dir: &Path,
    name: &str,
    source: &SourceSkill,
    errors: &mut Vec<DriftError>,
) -> Option<SkillIssue> {
    let entry = dir.join(name);
    let owned_name = || name.to_owned();
    match install(vendor) {
        Install::Link => {
            if !matches!(files.read_link(&entry), Ok(Some(_))) {
                return Some(SkillIssue::NotLink(owned_name()));
            }
            if !files.exists(&entry) {
                return Some(SkillIssue::Dangling(owned_name()));
            }
            (!files.is_dir(&entry) || !files.is_file(&entry.join("SKILL.md")))
                .then(|| SkillIssue::SourceGone(owned_name()))
        }
        Install::Copy => {
            if !files.is_dir(&entry) {
                return Some(SkillIssue::CopyMissing(owned_name()));
            }
            let hashed = hash(files, &source.dir, Some(name))
                .and_then(|expected| hash(files, &entry, None).map(|found| (expected, found)));
            match hashed {
                Ok((expected, found)) => {
                    (expected != found).then(|| SkillIssue::CopyStale(owned_name()))
                }
                Err(TreeHashError::NotUtf8(path)) => {
                    errors.push(DriftError::SkillNotUtf8 { path });
                    None
                }
                Err(TreeHashError::Unreadable { path, .. }) => {
                    errors.push(DriftError::SkillUnreadable { path });
                    None
                }
            }
        }
    }
}
