//! `cargo dev release check <tag>`: judges a pushed release tag before anything is built, and again before anything
//! is published.
//!
//! The release workflow's plan and publish jobs both run it. Every failure is one line, `release-check: <check>:
//! <detail>`, and what cannot be read or asked is a failure. It reads the checkout and its tags, the push event, and
//! the event repository's releases and release runs, and writes nothing.
//!
//! [`verify`] judges the release once it is published, and [`body()`] puts the install instructions on its page.

mod body;
mod promotion;
mod verify;

use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use cargo_metadata::{Metadata, MetadataCommand};
use semver::Version;
use serde_json::Value;

pub(super) use body::body;

use crate::{architecture::CLI, notes};

/// The one repository of official releases, and the one it is transferred from, which never publishes.
const OFFICIAL: &str = "c5xlabs/winter-workspace";
const PRE_TRANSFER: &str = "paul-gross/winter";

/// The release workflow's configuration, under the repository root.
const DIST: &str = "dist-workspace.toml";

/// The custom jobs each list of [`DIST`] must hold.
const REQUIRED_JOBS: [(&str, &[&str]); 3] = [
    ("plan-jobs", &["./release-check-plan"]),
    (
        "publish-jobs",
        &["./release-check", "./release-smoke", "./release-formula"],
    ),
    (
        "post-announce-jobs",
        &["./release-verify", "./release-body"],
    ),
];

/// cargo-dist's own publish job that writes the live tap.
const TAP_JOB: &str = "homebrew";

pub(super) use verify::verify;

type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// Whose release a tag push makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Official,
    Rehearsal,
}

/// Runs every check of `tag` and returns 1 when any failed, and 0 otherwise.
pub(super) fn check(tag: &str, cargo: &Path, env: Env, root: &Path, err: &mut dyn Write) -> u8 {
    let mut failures = Vec::new();
    match parse_tag(tag) {
        None => failures.push((
            "tag-format",
            format!("`{tag}` is not vX.Y.Z or vX.Y.Z-rc.N"),
        )),
        Some(version) => tagged(tag, &version, cargo, env, root, &mut failures),
    }
    for failure in required_jobs(root) {
        failures.push(("required-jobs", failure));
    }
    for (check, detail) in &failures {
        let detail = detail.trim().replace('\n', "\\n").replace('\r', "\\r");
        let _ = writeln!(err, "release-check: {check}: {detail}");
    }
    u8::from(!failures.is_empty())
}

/// The checks that need a well-formed tag.
fn tagged(
    tag: &str,
    version: &Version,
    cargo: &Path,
    env: Env,
    root: &Path,
    failures: &mut Vec<(&'static str, String)>,
) {
    let metadata = cargo_metadata(cargo, root);
    let repository = metadata
        .as_ref()
        .map_err(String::clone)
        .and_then(|metadata| release_repository(tag, version, metadata, env));
    if let Err(detail) = &repository {
        failures.push(("repository", detail.clone()));
    }
    match &metadata {
        Ok(metadata) => {
            for detail in version_mismatches(version, metadata, root) {
                failures.push(("version-agrees", detail));
            }
        }
        Err(detail) => failures.push(("version-agrees", detail.clone())),
    }
    for detail in notes::uncut(root, &stable(version)) {
        failures.push(("notes-present", detail));
    }
    // Only an accepted repository is asked for its releases, and only the official one is accepted for a stable tag.
    if let (Ok(repository), Ok(metadata)) = (&repository, &metadata) {
        let releases = releases(repository);
        if version.pre.is_empty() {
            let stable = promotion::Stable {
                root,
                repository,
                tag,
                version,
                members: metadata.packages.iter().map(|p| p.name.as_str()).collect(),
            };
            for detail in stable.failures(&releases) {
                failures.push(("promotion", detail));
            }
        }
        if let Err(detail) = not_published(repository, tag, &releases) {
            failures.push(("not-published", detail));
        }
    }
}

/// The metadata of the checkout's workspace members, read offline.
fn cargo_metadata(cargo: &Path, root: &Path) -> Result<Metadata, String> {
    MetadataCommand::new()
        .cargo_path(cargo)
        .current_dir(root)
        .no_deps()
        .other_options(["--offline".to_owned()])
        .exec()
        .map_err(|e| format!("cannot read the Cargo metadata: {e}"))
}

/// The value of a variable GitHub Actions sets.
fn variable(env: Env, key: &str) -> Result<String, String> {
    env(key)
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{key} is not set"))
}

/// The version of a `vX.Y.Z` or `vX.Y.Z-rc.N` tag, N counting from 1.
pub(crate) fn parse_tag(tag: &str) -> Option<Version> {
    let version = Version::parse(tag.strip_prefix('v')?).ok()?;
    let candidate = version
        .pre
        .strip_prefix("rc.")
        .is_some_and(|n| n.parse::<u64>().is_ok_and(|n| n > 0));
    (version.build.is_empty() && (version.pre.is_empty() || candidate)).then_some(version)
}

/// `X.Y.Z` of a version, whose notes its candidates share.
fn stable(version: &Version) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.patch)
}

/// The lower-case `owner/repo` this tag push may publish to: the repository that received it, and no other.
fn release_repository(
    tag: &str,
    version: &Version,
    metadata: &Metadata,
    env: Env,
) -> Result<String, String> {
    let repository = variable(env, "GITHUB_REPOSITORY")?.to_ascii_lowercase();
    let event_name = variable(env, "GITHUB_EVENT_NAME")?;
    if event_name != "push" {
        return Err(format!("expected a push event, not `{event_name}`"));
    }
    let event = fs::read(variable(env, "GITHUB_EVENT_PATH")?)
        .map_err(|e| format!("cannot read the push event: {e}"))?;
    let event: Value = serde_json::from_slice(&event)
        .map_err(|e| format!("cannot read the push event as JSON: {e}"))?;

    let pushed = format!("refs/tags/{tag}");
    if event["ref"].as_str() != Some(&pushed) {
        return Err(format!("the event pushed {}, not {pushed}", event["ref"]));
    }
    let described = &event["repository"];
    if !described["full_name"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(&repository))
    {
        return Err(format!(
            "the event describes {}, not {repository}",
            described["full_name"]
        ));
    }
    let url = metadata
        .packages
        .iter()
        .find(|package| package.name.as_str() == CLI)
        .and_then(|package| package.repository.as_deref())
        .unwrap_or_default();
    let expected = format!("https://github.com/{repository}");
    if !url.eq_ignore_ascii_case(&expected) {
        return Err(format!("package {CLI} names `{url}`, not {expected}"));
    }
    let flag = |name: &str| {
        described[name].as_bool().ok_or_else(|| {
            format!(
                "event.repository.{name} is {}, not a boolean",
                described
                    .get(name)
                    .map_or("missing".to_owned(), Value::to_string)
            )
        })
    };
    let candidate = !version.pre.is_empty();
    classify(&repository, flag("fork")?, flag("private")?, candidate)?;
    Ok(repository)
}

/// Whose release a tag pushed to `repository`, in lower case, makes. The reserved names are judged first, so
/// neither can become a rehearsal.
fn classify(
    repository: &str,
    fork: bool,
    private: bool,
    candidate: bool,
) -> Result<Source, String> {
    match repository {
        PRE_TRANSFER => Err(format!("{PRE_TRANSFER} never publishes")),
        OFFICIAL if fork => Err(format!("{OFFICIAL} is a fork; only the original publishes")),
        OFFICIAL => Ok(Source::Official),
        _ if !fork => Err(format!("{repository} is neither {OFFICIAL} nor a fork")),
        _ if private => Err(format!(
            "{repository} is private; only a public fork rehearses"
        )),
        _ if !candidate => Err(format!(
            "{repository} is a fork; it publishes candidates only"
        )),
        _ => Ok(Source::Rehearsal),
    }
}

/// Every version that differs from the tag's: the workspace's, and each member's.
fn version_mismatches(version: &Version, metadata: &Metadata, root: &Path) -> Vec<String> {
    let mut mismatches = Vec::new();
    match read_toml(root, "Cargo.toml") {
        Ok(manifest) => {
            let found = manifest
                .get("workspace")
                .and_then(|workspace| workspace.get("package")?.get("version")?.as_str())
                .unwrap_or_default();
            if found != version.to_string() {
                mismatches.push(format!(
                    "the tag is {version} but [workspace.package] version is `{found}`"
                ));
            }
        }
        Err(e) => mismatches.push(e),
    }
    if !metadata.packages.iter().any(|p| p.name.as_str() == CLI) {
        mismatches.push(format!("the workspace has no package {CLI}"));
    }
    for package in &metadata.packages {
        if package.version != *version {
            mismatches.push(format!(
                "the tag is {version} but package {} is {}",
                package.name, package.version
            ));
        }
    }
    mismatches
}

/// One release of a repository. A flag GitHub did not answer as a boolean is `None`.
struct Release {
    tag: String,
    draft: Option<bool>,
    prerelease: Option<bool>,
}

/// Every release of `repository`. They are listed rather than one looked up, since GitHub answers an unreadable
/// repository and an absent release alike.
fn releases(repository: &str) -> Result<Vec<Release>, String> {
    gh(
        ".[] | {tag_name, draft, prerelease}",
        &format!("repos/{repository}/releases?per_page=100"),
    )?
    .iter()
    .map(|release| {
        Ok(Release {
            tag: release["tag_name"]
                .as_str()
                .ok_or_else(|| format!("a release without a tag: {release}"))?
                .to_owned(),
            draft: release["draft"].as_bool(),
            prerelease: release["prerelease"].as_bool(),
        })
    })
    .collect()
}

/// `repository` holds no release of `tag`.
fn not_published(
    repository: &str,
    tag: &str,
    releases: &Result<Vec<Release>, String>,
) -> Result<(), String> {
    match releases {
        Err(e) => Err(format!(
            "cannot tell whether {repository} has released {tag}: {e}"
        )),
        Ok(releases) if releases.iter().any(|release| release.tag == tag) => {
            Err(format!("{repository} already has a release of {tag}"))
        }
        Ok(_) => Ok(()),
    }
}

/// The JSON values that the `filter` of `gh` picks from every page of the GitHub API's answer to `path`.
fn gh(filter: &str, path: &str) -> Result<Vec<Value>, String> {
    let output = Command::new("gh")
        .args(["api", "--hostname", "github.com", "--paginate"])
        .args(["--jq", filter, path])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run gh: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("gh: {}: {}", output.status, stderr.trim()));
    }
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter()
        .collect::<Result<_, _>>()
        .map_err(|e| format!("cannot read the answer of gh: {e}"))
}

/// What [`DIST`] lacks of the whole release workflow, and the tap job it must not have.
fn required_jobs(root: &Path) -> Vec<String> {
    let config = match read_toml(root, DIST) {
        Ok(config) => config,
        Err(e) => return vec![e],
    };
    let jobs = |list: &str| -> Vec<&str> {
        config
            .get("dist")
            .and_then(|dist| dist.get(list)?.as_array())
            .map(|jobs| jobs.iter().filter_map(toml::Value::as_str).collect())
            .unwrap_or_default()
    };
    let mut failures = Vec::new();
    for (list, required) in REQUIRED_JOBS {
        let found = jobs(list);
        for job in required.iter().filter(|job| !found.contains(job)) {
            failures.push(format!("{DIST} {list} lacks {job}"));
        }
    }
    if jobs("publish-jobs").contains(&TAP_JOB) {
        failures.push(format!(
            "{DIST} publish-jobs lists `{TAP_JOB}`, which writes the live tap"
        ));
    }
    failures
}

fn read_toml(root: &Path, file: &str) -> Result<toml::Table, String> {
    let text = match fs::read_to_string(root.join(file)) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(format!("{file} is missing")),
        Err(e) => return Err(format!("cannot read {file}: {e}")),
    };
    toml::from_str(&text).map_err(|e| format!("cannot read {file}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_release_tags_have_a_version() {
        for tag in ["v0.1.0", "v10.20.30", "v0.1.0-rc.1", "v0.1.0-rc.12"] {
            assert_eq!(format!("v{}", parse_tag(tag).unwrap()), tag);
        }
        for tag in [
            "",
            "v",
            "0.1.0",
            "v0.1",
            "v01.1.0",
            "v0.1.0-rc",
            "v0.1.0-rc.0",
            "v0.1.0-rc.01",
            "v0.1.0-rc.1.2",
            "v0.1.0-beta.1",
            "v0.1.0+build",
            "v0.1.0-rc.1+build",
            "V0.1.0",
            "v0.1.0 ",
            "vv0.1.0",
        ] {
            assert_eq!(parse_tag(tag), None, "{tag:?}");
        }
    }

    /// Every combination: the reserved names are never rehearsals.
    #[test]
    fn a_repository_has_one_source_or_none() {
        for fork in [false, true] {
            for private in [false, true] {
                for candidate in [false, true] {
                    let source = |repository| classify(repository, fork, private, candidate).ok();
                    assert_eq!(source(PRE_TRANSFER), None);
                    assert_eq!(source(OFFICIAL), (!fork).then_some(Source::Official));
                    assert_eq!(
                        source("example/fork"),
                        (fork && !private && candidate).then_some(Source::Rehearsal)
                    );
                }
            }
        }
    }
}
