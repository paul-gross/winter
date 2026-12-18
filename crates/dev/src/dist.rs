//! `cargo dev dist check` and `cargo dev dist build`: the Workspace release assets, planned and built with the
//! pinned `cargo-dist` that `scripts/bootstrap-tools.sh` installs as `.tools/bin/dist`.
//!
//! [`check`] compares the generated release workflow with its inputs, plans the current version and a candidate and a
//! stable build of it in a scratch copy of the manifests, and compiles nothing. [`build`] builds the host's release target and checks the archive it leaves. The rules
//! that judge a plan and an archive are plain functions of what they are given, so tests reach each of them
//! without the real tool. Process running, the deadline and interrupts stay in [`crate::step`].

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use crate::notices::pinned_tool;
use crate::step::{self, Outcome, Step};

/// The pinned tool, under the repository root.
pub const TOOL: &str = ".tools/bin/dist";

/// What the bootstrap records beside the tool: the digest of the archive it was verified from.
const TOOL_DIGEST: &str = ".tools/bin/dist.sha256";

/// The key prefix of the tool's digest pins in [`PINS`].
const PIN_PREFIX: &str = "CARGO_DIST_SHA256_";

/// The package and executable that are released.
pub(crate) const APP: &str = "winter-workspace";

/// The release targets, as `dist-workspace.toml` lists them.
pub const TARGETS: [&str; 4] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-musl",
];

/// The executable inside an archive.
pub(crate) const EXECUTABLE: &str = "winter-workspace";

/// The files of an archive besides the executable; each is the committed file of that name, verbatim.
const COMMITTED: [&str; 5] = [
    "CHANGELOG.md",
    "LICENSE",
    "README.md",
    "THIRD-PARTY-NOTICES.md",
    "component.toml",
];

/// Where a build leaves its assets, under the repository root.
const DISTRIB: &str = "target/distrib";

/// The release workflow the tool generates from `dist-workspace.toml`.
const WORKFLOW: &str = ".github/workflows/release.yml";

/// The file `release-check-plan.yml` leaves for the release workflow's host job, among the manifests of the builds.
pub const PLAN_MARKER: &str = "release-check-plan-dist-manifest.json";

/// What [`PLAN_MARKER`] holds until every check of the plan job passed: `dist host` must fail on it.
pub const PLAN_BLOCKED: &str = "release-check-plan has not passed";

/// What [`PLAN_MARKER`] holds afterwards: `dist host` must ignore it.
pub const PLAN_CLEARED: &str = "{}";

/// The files a scratch copy takes from the repository root.
const ROOT_FILES: [&str; 8] = [
    "Cargo.toml",
    "Cargo.lock",
    "dist-workspace.toml",
    "CHANGELOG.md",
    "LICENSE",
    "README.md",
    "THIRD-PARTY-NOTICES.md",
    "component.toml",
];

/// The names the plan must list: per target an archive and its sidecar, then the global assets.
fn expected_artifacts() -> Vec<String> {
    let mut names: Vec<String> = TARGETS
        .iter()
        .flat_map(|target| {
            let archive = archive_name(target);
            [format!("{archive}.sha256"), archive]
        })
        .collect();
    names.push("sha256.sum".to_owned());
    names.push(format!("{APP}.rb"));
    names.sort();
    names
}

pub(crate) fn archive_name(target: &str) -> String {
    format!("{APP}-{target}.tar.xz")
}

/// The files an archive holds, each once, sorted.
pub(crate) fn expected_members() -> Vec<String> {
    let mut members: Vec<String> = COMMITTED.iter().map(|name| (*name).to_owned()).collect();
    members.push(EXECUTABLE.to_owned());
    members.sort();
    members
}

/// The faults of a plan: `manifest` is `dist plan --output-format=json` for `tag`, and `prerelease` is what the
/// tag's version says. An empty answer means the plan lists exactly the expected assets.
pub fn plan_faults(manifest: &str, tag: &str, prerelease: bool) -> Vec<String> {
    let value: serde_json::Value = match serde_json::from_str(manifest) {
        Ok(value) => value,
        Err(e) => return vec![format!("the plan for {tag} is not JSON: {e}")],
    };
    let mut faults = Vec::new();

    if value["announcement_is_prerelease"].as_bool() != Some(prerelease) {
        faults.push(format!(
            "the plan for {tag} has the prerelease flag {}, expected {prerelease}",
            value["announcement_is_prerelease"]
        ));
    }
    // Without it the generated workflow skips every publish check of a candidate and still announces it.
    if value["publish_prereleases"].as_bool() != Some(true) {
        faults.push(format!(
            "the plan for {tag} has publish_prereleases {}, expected true",
            value["publish_prereleases"]
        ));
    }
    let apps: Vec<&str> = value["releases"]
        .as_array()
        .map(|releases| {
            releases
                .iter()
                .filter_map(|release| release["app_name"].as_str())
                .collect()
        })
        .unwrap_or_default();
    if apps != [APP] {
        faults.push(format!(
            "the plan for {tag} releases {apps:?}, expected only {APP}"
        ));
    }

    let artifacts = value["artifacts"].as_object().cloned().unwrap_or_default();
    let mut found: Vec<&str> = artifacts.keys().map(String::as_str).collect();
    found.sort_unstable();
    let expected = expected_artifacts();
    for name in &found {
        if !expected.iter().any(|e| e == name) {
            faults.push(format!("the plan for {tag} lists the extra asset {name}"));
        }
    }
    for name in &expected {
        if !found.contains(&name.as_str()) {
            faults.push(format!("the plan for {tag} omits the asset {name}"));
        }
    }

    for (name, artifact) in &artifacts {
        if artifact["kind"] != "executable-zip" {
            continue;
        }
        let mut members: Vec<&str> = artifact["assets"]
            .as_array()
            .map(|assets| assets.iter().filter_map(|a| a["name"].as_str()).collect())
            .unwrap_or_default();
        members.sort_unstable();
        if members != expected_members() {
            faults.push(format!(
                "the archive {name} of the plan for {tag} lists {members:?}, expected {:?}",
                expected_members()
            ));
        }
    }
    faults
}

/// The faults of one archive's digest: `digest` is the SHA-256 of its compressed bytes, `sidecar` the text of its
/// `<archive>.sha256` (one line: the digest, then the archive's own name) and `aggregate` the text of `sha256.sum`, each when there is one to judge. The digest is the
/// one the sidecar starts with and the one on the aggregate's single line for the archive.
pub fn checksum_faults(
    archive: &str,
    digest: &str,
    sidecar: Option<&str>,
    aggregate: Option<&str>,
) -> Vec<String> {
    let mut faults = Vec::new();
    if let Some(recorded) = sidecar {
        let lines: Vec<&str> = recorded.lines().filter(|l| !l.trim().is_empty()).collect();
        let first = lines.first().copied().unwrap_or_default();
        let recorded_digest = first.get(..64).unwrap_or(first);
        if recorded_digest != digest {
            faults.push(format!(
                "its SHA-256 is {digest} but {archive}.sha256 says `{recorded_digest}`"
            ));
        }
        let named = first
            .get(64..)
            .unwrap_or_default()
            .trim()
            .trim_start_matches('*');
        if lines.len() > 1 {
            faults.push(format!(
                "{archive}.sha256 holds {} lines, not one",
                lines.len()
            ));
        } else if !named.is_empty() && named != archive {
            faults.push(format!("{archive}.sha256 names `{named}`, not {archive}"));
        }
    }
    if let Some(aggregate) = aggregate {
        let recorded: Vec<&str> = aggregate
            .lines()
            .filter_map(|line| line.split_once(char::is_whitespace))
            .filter(|(_, name)| name.trim().trim_start_matches('*') == archive)
            .map(|(recorded, _)| recorded)
            .collect();
        if recorded != [digest] {
            faults.push(format!(
                "its SHA-256 is {digest} but sha256.sum says {recorded:?}"
            ));
        }
    }
    faults
}

/// The faults of an archive's listing: `listing` is one member path per line, and `root` the one directory
/// every member must sit in. Each of the six files appears exactly once and nothing else does.
pub fn listing_faults(listing: &str, root: &str) -> Vec<String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut faults = Vec::new();
    for line in listing.lines().filter(|line| !line.is_empty()) {
        let path = line.trim_start_matches("./");
        if path.trim_end_matches('/') == root {
            continue;
        }
        match path.strip_prefix(&format!("{root}/")) {
            Some(name) if expected_members().iter().any(|m| m == name) => {
                *counts.entry(name.to_owned()).or_default() += 1;
            }
            Some(name) => faults.push(format!("the archive holds the extra entry {name}")),
            None => faults.push(format!("the archive holds {path} outside its root {root}")),
        }
    }
    for name in expected_members() {
        match counts.get(&name) {
            None => faults.push(format!("the archive omits {name}")),
            Some(1) => {}
            Some(n) => faults.push(format!("the archive holds {name} {n} times")),
        }
    }
    faults
}

/// The faults of an extracted archive: `extracted` is the directory it was unpacked into, `root` the directory
/// the archive must hold, and `committed` the repository root. The tree is exactly `root` with the six regular
/// files, the executable is executable, and the other five equal the committed files byte for byte.
pub fn tree_faults(extracted: &Path, root: &str, committed: &Path) -> Vec<String> {
    let mut faults = Vec::new();
    let top = names_in(extracted);
    if top != [root.to_owned()] {
        faults.push(format!(
            "the archive's top level is {top:?}, expected only {root}"
        ));
    }
    let dir = extracted.join(root);
    let members = names_in(&dir);
    for name in &members {
        if !expected_members().contains(name) {
            faults.push(format!("the archive holds the extra entry {name}"));
        }
    }
    for name in expected_members() {
        let path = dir.join(&name);
        match fs::symlink_metadata(&path) {
            Err(_) => faults.push(format!("the archive omits {name}")),
            Ok(meta) if !meta.file_type().is_file() => {
                faults.push(format!("the archive's {name} is not a regular file"));
            }
            Ok(meta) if name == EXECUTABLE => {
                if meta.permissions().mode() & 0o111 == 0 {
                    faults.push(format!("the archive's {name} is not executable"));
                }
            }
            Ok(_) => {
                let found = fs::read(&path).unwrap_or_default();
                match fs::read(committed.join(&name)) {
                    Ok(want) if want == found => {}
                    Ok(_) => faults.push(format!(
                        "the archive's {name} differs from the committed file"
                    )),
                    Err(e) => faults.push(format!("cannot read the committed {name}: {e}")),
                }
            }
        }
    }
    faults
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The release target of the host, which `dist build` builds natively.
pub fn host_target(os: &str, arch: &str) -> Result<&'static str, String> {
    match (os, arch) {
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-musl"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        _ => Err(format!("no release target for {os} on {arch}")),
    }
}

/// The version a candidate and a stable build of the manifest's version carry: `X.Y.Z-rc.1` and `X.Y.Z`.
pub fn versions(manifest: &str) -> Result<(String, String), String> {
    let table: toml::Table = toml::from_str(manifest).map_err(|e| format!("Cargo.toml: {e}"))?;
    let version = table
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str)
        .ok_or("Cargo.toml: no [workspace.package] version")?;
    let parsed = semver::Version::parse(version).map_err(|e| format!("Cargo.toml: {e}"))?;
    let stable = format!("{}.{}.{}", parsed.major, parsed.minor, parsed.patch);
    Ok((format!("{stable}-rc.1"), stable))
}

/// Runs `step`, failing with a line that names `what` unless it passes.
fn run(
    step: &Step,
    what: &str,
    deadline: Duration,
    err: &mut dyn std::io::Write,
) -> Result<(), String> {
    match step::run_step(step, deadline, err) {
        Outcome::Passed => Ok(()),
        Outcome::Failed => Err(format!("{} failed on {what}", step.name)),
        Outcome::Interrupted => Err("interrupted".to_owned()),
    }
}

/// A step that runs `script` with `/bin/sh`, whose `$1…` are `args`.
fn shell(name: &'static str, script: &str, args: &[&Path]) -> Step {
    let mut all: Vec<OsString> = vec!["-c".into(), script.into(), "sh".into()];
    all.extend(args.iter().map(|a| a.as_os_str().to_owned()));
    Step {
        name,
        program: "/bin/sh".into(),
        args: all,
    }
}

/// Copies what `dist plan` reads into `scratch`, at `version`: the manifests and a stub source for every target
/// of every package, so each package that would release shows in the plan. No git repository, no real source.
fn scratch_copy(root: &Path, scratch: &Path, version: &str, current: &str) -> Result<(), String> {
    let io = |what: &str, e: std::io::Error| format!("cannot copy {what} for the plan: {e}");
    let manifest = fs::read_to_string(root.join("Cargo.toml")).map_err(|e| io("Cargo.toml", e))?;
    let old = format!("\nversion = \"{current}\"\n");
    let new = format!("\nversion = \"{version}\"\n");
    if !manifest.contains(&old) {
        return Err(format!(
            "Cargo.toml: cannot find the workspace version {current}"
        ));
    }
    fs::write(scratch.join("Cargo.toml"), manifest.replacen(&old, &new, 1))
        .map_err(|e| io("Cargo.toml", e))?;
    for file in ROOT_FILES.iter().filter(|f| **f != "Cargo.toml") {
        fs::copy(root.join(file), scratch.join(file)).map_err(|e| io(file, e))?;
    }

    // The tool refuses to plan beside a workflow that is missing or not what it would generate.
    let workflow = scratch.join(WORKFLOW);
    fs::create_dir_all(workflow.parent().unwrap_or(scratch)).map_err(|e| io(WORKFLOW, e))?;
    fs::copy(root.join(WORKFLOW), &workflow).map_err(|e| io(WORKFLOW, e))?;

    let table: toml::Table = toml::from_str(&manifest).map_err(|e| format!("Cargo.toml: {e}"))?;
    let members = table
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .ok_or("Cargo.toml: no workspace members")?;
    for member in members.iter().filter_map(toml::Value::as_str) {
        let from = root.join(member);
        let to = scratch.join(member);
        fs::create_dir_all(to.join("src")).map_err(|e| io(member, e))?;
        fs::copy(from.join("Cargo.toml"), to.join("Cargo.toml")).map_err(|e| io(member, e))?;
        for (source, stub) in [
            ("src/main.rs", "fn main() {}\n"),
            ("src/lib.rs", ""),
            ("build.rs", "fn main() {}\n"),
        ] {
            if from.join(source).is_file() {
                fs::write(to.join(source), stub).map_err(|e| io(member, e))?;
            }
        }
    }
    Ok(())
}

/// Runs the `sh` script `script`, whose last command is the tool, in `directory` with `argument` as its `$3`. Answers
/// its stdout, or its closing diagnostic when it fails. `what` names the run.
fn run_tool(
    (name, script): (&'static str, &str),
    [directory, tool, argument]: [&Path; 3],
    what: &str,
    deadline: Duration,
    err: &mut dyn std::io::Write,
) -> Result<String, String> {
    let outputs =
        tempfile::tempdir().map_err(|e| format!("cannot create a scratch directory: {e}"))?;
    let out = outputs.path().join("out");
    let log = outputs.path().join("log");
    let step = shell(
        name,
        &format!(
            "cd \"$1\" && export CARGO_NET_OFFLINE=true && exec \"$2\" {script} >\"$4\" 2>\"$5\""
        ),
        &[directory, tool, argument, &out, &log],
    );
    if let Err(e) = run(&step, what, deadline, err) {
        let log = fs::read_to_string(&log).unwrap_or_default();
        let detail: Vec<&str> = log
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let last = detail.len().saturating_sub(4);
        return Err(format!("{e}: {}", detail[last..].join(" ")));
    }
    fs::read_to_string(&out).map_err(|e| format!("{name} wrote no output on {what}: {e}"))
}

/// The committed release workflow is what the tool generates from its inputs.
fn drift(
    tool: &Path,
    root: &Path,
    deadline: Duration,
    err: &mut dyn std::io::Write,
) -> Result<(), String> {
    run_tool(
        ("dist generate", "generate --check"),
        [root, tool, Path::new("")],
        &format!("{WORKFLOW}; run {TOOL} generate and commit the result"),
        deadline,
        err,
    )
    .map(|_| ())
}

/// Plans `version` in a scratch copy and answers the faults of the plan.
fn plan_one(
    tool: &Path,
    root: &Path,
    version: &str,
    current: &str,
    deadline: Duration,
    err: &mut dyn std::io::Write,
) -> Result<Vec<String>, String> {
    let scratch =
        tempfile::tempdir().map_err(|e| format!("cannot create a scratch directory: {e}"))?;
    scratch_copy(root, scratch.path(), version, current)?;
    let tag = format!("v{version}");
    let manifest = run_tool(
        ("dist plan", "plan --tag \"$3\" --output-format=json"),
        [scratch.path(), tool, Path::new(&tag)],
        &format!("the plan for {tag}"),
        deadline,
        err,
    )?;
    Ok(plan_faults(&manifest, &tag, version.contains('-')))
}

/// The host step of the release workflow fails while [`PLAN_MARKER`] is blocked and passes once it is cleared.
fn marker_faults(
    tool: &Path,
    root: &Path,
    current: &str,
    deadline: Duration,
    err: &mut dyn std::io::Write,
) -> Result<Vec<String>, String> {
    let scratch =
        tempfile::tempdir().map_err(|e| format!("cannot create a scratch directory: {e}"))?;
    scratch_copy(root, scratch.path(), current, current)?;
    let distrib = scratch.path().join(DISTRIB);
    fs::create_dir_all(&distrib).map_err(|e| format!("cannot create {DISTRIB}: {e}"))?;
    let tag = format!("v{current}");
    let mut host = |text: &str, what: &str| {
        fs::write(distrib.join(PLAN_MARKER), text)
            .map_err(|e| format!("cannot write {PLAN_MARKER}: {e}"))?;
        let script = "host --tag \"$3\" --steps=upload --steps=release --output-format=json";
        let arguments = [scratch.path(), tool, Path::new(&tag)];
        Ok::<_, String>(run_tool(
            ("dist host", script),
            arguments,
            what,
            deadline,
            err,
        ))
    };
    let mut faults = Vec::new();
    if let Err(e) = host(PLAN_CLEARED, "a cleared plan check")? {
        faults.push(e);
    }
    if host(PLAN_BLOCKED, "a failed plan check, as it must")?.is_ok() {
        faults.push(format!(
            "dist host accepts a blocked {PLAN_MARKER}, so a failed plan check could be announced"
        ));
    }
    Ok(faults)
}

/// `cargo dev dist check`, the checks a commit passes before it is tagged: the generated release workflow matches its
/// inputs; the plans of the current version, and of a candidate and a stable build of it, each list exactly the
/// expected assets and publish prereleases; and a failed plan check stops the host job. Answers every failure; the
/// checkout is never changed.
pub fn check(root: &Path, deadline: Duration, err: &mut dyn std::io::Write) -> Vec<String> {
    let tool = match pinned_tool(root, TOOL, TOOL_DIGEST, PIN_PREFIX) {
        Ok(tool) => tool,
        Err(e) => return vec![e],
    };
    let manifest = match fs::read_to_string(root.join("Cargo.toml")) {
        Ok(text) => text,
        Err(e) => return vec![format!("cannot read Cargo.toml: {e}")],
    };
    let (candidate, stable) = match versions(&manifest) {
        Ok(versions) => versions,
        Err(e) => return vec![e],
    };
    let Some(current) = workspace_version(&manifest) else {
        return vec!["Cargo.toml: no workspace version".to_owned()];
    };
    // The tool runs nothing else beside a workflow that drifted.
    if let Err(e) = drift(&tool, root, deadline, err) {
        return vec![e];
    }
    let mut faults = Vec::new();
    let mut planned = vec![current.clone(), candidate, stable];
    planned.sort();
    planned.dedup();
    for version in planned {
        match plan_one(&tool, root, &version, &current, deadline, err) {
            Ok(found) => faults.extend(found),
            Err(e) => faults.push(e),
        }
    }
    match marker_faults(&tool, root, &current, deadline, err) {
        Ok(found) => faults.extend(found),
        Err(e) => faults.push(e),
    }
    faults
}

/// The version of the workspace package, as `Cargo.toml` spells it.
pub(crate) fn workspace_version(manifest: &str) -> Option<String> {
    let table: toml::Table = toml::from_str(manifest).ok()?;
    table
        .get("workspace")?
        .get("package")?
        .get("version")?
        .as_str()
        .map(str::to_owned)
}

/// `cargo dev dist build`: builds the release archive of `target` with the pinned tool, leaving it and the
/// global assets in `target/distrib/`, and answers the faults of what it left. Never runs or installs the
/// packaged binary. `env` looks up one variable of the driver's environment.
pub fn build(
    root: &Path,
    target: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
    deadline: Duration,
    err: &mut dyn std::io::Write,
) -> Vec<String> {
    let tool = match pinned_tool(root, TOOL, TOOL_DIGEST, PIN_PREFIX) {
        Ok(tool) => tool,
        Err(e) => return vec![e],
    };
    if target.contains("linux") && !has_c_compiler(target, env) {
        return vec![format!(
            "no C compiler for {target}: install musl-tools so `musl-gcc` is on PATH, or set CC_{}",
            target.replace('-', "_")
        )];
    }
    let scratch = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(e) => return vec![format!("cannot create a scratch directory: {e}")],
    };
    let manifest = scratch.path().join("dist-manifest.json");
    let step = shell(
        "dist build",
        &format!(
            "cd \"$1\" && exec \"$2\" build --artifacts=all --target={target} --output-format=json >\"$3\""
        ),
        &[root, &tool, &manifest],
    );
    if let Err(e) = run(&step, &format!("the {target} build"), deadline, err) {
        return vec![e];
    }

    let distrib = root.join(DISTRIB);
    let archive = distrib.join(archive_name(target));
    let mut faults = Vec::new();
    for name in [
        archive_name(target),
        format!("{}.sha256", archive_name(target)),
        "sha256.sum".to_owned(),
        format!("{APP}.rb"),
    ] {
        if !distrib.join(&name).is_file() {
            faults.push(format!("the build left no {DISTRIB}/{name}"));
        }
    }
    if let Err(e) = fs::copy(&manifest, distrib.join("dist-manifest.json")) {
        faults.push(format!("cannot keep dist-manifest.json: {e}"));
    }
    if !archive.is_file() {
        return faults;
    }

    let listing = scratch.path().join("listing.txt");
    let list = shell("tar", "tar -tf \"$1\" >\"$2\"", &[&archive, &listing]);
    if let Err(e) = run(&list, "the archive", deadline, err) {
        faults.push(e);
        return faults;
    }
    let root_dir = format!("{APP}-{target}");
    let listed = fs::read_to_string(&listing).unwrap_or_default();
    faults.extend(listing_faults(&listed, &root_dir));
    let extracted = scratch.path().join("extracted");
    if let Err(e) = fs::create_dir(&extracted) {
        faults.push(format!("cannot create a scratch directory: {e}"));
        return faults;
    }
    let unpack = shell("tar", "tar -xf \"$1\" -C \"$2\"", &[&archive, &extracted]);
    match run(&unpack, "the archive", deadline, err) {
        Ok(()) => faults.extend(tree_faults(&extracted, &root_dir, root)),
        Err(e) => faults.push(e),
    }
    faults
}

/// Whether the C compiler that builds `target`'s C code is available: the caller's own `CC_<target>`, or
/// `musl-gcc` on `PATH`, which `.cargo/config.toml` names.
fn has_c_compiler(target: &str, env: &dyn Fn(&str) -> Option<OsString>) -> bool {
    if env(&format!("CC_{}", target.replace('-', "_"))).is_some() {
        return true;
    }
    env("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join("musl-gcc").is_file()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::Scratch;
    use serde_json::{Value, json};

    /// The plan the pinned tool gives for the expected assets.
    fn good_plan(prerelease: bool) -> Value {
        let mut artifacts = serde_json::Map::new();
        for name in expected_artifacts() {
            let assets: Vec<Value> = expected_members()
                .iter()
                .map(|n| json!({ "name": n }))
                .collect();
            let kind = if name.ends_with(".tar.xz") {
                "executable-zip"
            } else {
                "other"
            };
            artifacts.insert(name, json!({ "kind": kind, "assets": assets }));
        }
        json!({
            "announcement_is_prerelease": prerelease,
            "publish_prereleases": true,
            "releases": [{ "app_name": "winter-workspace" }],
            "artifacts": artifacts,
        })
    }

    fn faults(plan: &Value, prerelease: bool) -> Vec<String> {
        plan_faults(&plan.to_string(), "v0.1.0", prerelease)
    }

    #[test]
    fn the_expected_plan_has_no_fault() {
        assert_eq!(faults(&good_plan(false), false), Vec::<String>::new());
        assert_eq!(faults(&good_plan(true), true), Vec::<String>::new());
    }

    #[test]
    fn a_plan_that_is_not_json_is_a_fault() {
        assert_eq!(plan_faults("nope", "v0.1.0", false).len(), 1);
    }

    #[test]
    fn a_missing_extra_or_source_asset_is_a_fault() {
        let mut plan = good_plan(false);
        plan["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove("sha256.sum");
        let found = faults(&plan, false);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("omits the asset sha256.sum"));

        let mut plan = good_plan(false);
        plan["artifacts"]["source.tar.gz"] = json!({ "kind": "source-tarball" });
        let found = faults(&plan, false);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("extra asset source.tar.gz"));
    }

    #[test]
    fn an_auxiliary_package_is_a_fault() {
        let mut plan = good_plan(false);
        plan["releases"] = json!([
            { "app_name": "winter-workspace" },
            { "app_name": "winter-workspace-dev" }
        ]);

        let found = faults(&plan, false);

        assert_eq!(found.len(), 1);
        assert!(found[0].contains("winter-workspace-dev"));
    }

    #[test]
    fn a_wrong_prerelease_flag_is_a_fault() {
        assert!(faults(&good_plan(true), false)[0].contains("prerelease flag"));
        assert!(faults(&good_plan(false), true)[0].contains("prerelease flag"));
    }

    #[test]
    fn a_plan_that_does_not_publish_prereleases_is_a_fault() {
        for value in [json!(false), Value::Null] {
            let mut plan = good_plan(true);
            plan["publish_prereleases"] = value;
            let found = faults(&plan, true);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("publish_prereleases"));
        }
    }

    #[test]
    fn an_archive_of_the_plan_with_a_missing_or_extra_file_is_a_fault() {
        let name = archive_name("x86_64-apple-darwin");
        let mut plan = good_plan(false);
        plan["artifacts"][&name]["assets"]
            .as_array_mut()
            .unwrap()
            .pop();
        assert!(faults(&plan, false)[0].contains(&name));

        let mut plan = good_plan(false);
        plan["artifacts"][&name]["assets"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "extra" }));
        assert!(faults(&plan, false)[0].contains(&name));
    }

    #[test]
    fn a_listing_holds_each_of_the_six_files_once() {
        let root = "winter-workspace-x86_64-unknown-linux-musl";
        let mut lines = vec![format!("{root}/")];
        lines.extend(expected_members().iter().map(|m| format!("{root}/{m}")));
        assert_eq!(
            listing_faults(&lines.join("\n"), root),
            Vec::<String>::new()
        );

        let mut doubled = lines.clone();
        doubled.push(format!("{root}/LICENSE"));
        assert!(listing_faults(&doubled.join("\n"), root)[0].contains("LICENSE 2 times"));

        let mut extra = lines.clone();
        extra.push(format!("{root}/notes.txt"));
        extra.push("stray".to_owned());
        let found = listing_faults(&extra.join("\n"), root);
        assert!(found.iter().any(|f| f.contains("extra entry notes.txt")));
        assert!(found.iter().any(|f| f.contains("stray outside its root")));

        lines.retain(|l| !l.ends_with("README.md"));
        assert!(listing_faults(&lines.join("\n"), root)[0].contains("omits README.md"));
    }

    /// A checkout holding the committed files, and an extracted archive of them under `root`.
    fn extracted(scratch: &Scratch, root: &str) -> (PathBuf, PathBuf) {
        let committed = scratch.path().join("committed");
        let tree = scratch.path().join("tree");
        fs::create_dir_all(&committed).unwrap();
        fs::create_dir_all(tree.join(root)).unwrap();
        for name in COMMITTED {
            fs::write(committed.join(name), format!("committed {name}")).unwrap();
            fs::write(tree.join(root).join(name), format!("committed {name}")).unwrap();
        }
        let exe = tree.join(root).join(EXECUTABLE);
        fs::write(&exe, "binary").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        (committed, tree)
    }

    use std::path::PathBuf;

    #[test]
    fn an_extracted_archive_of_the_committed_files_has_no_fault() {
        let scratch = Scratch::new("dist-tree-ok");
        let (committed, tree) = extracted(&scratch, "r");

        assert_eq!(tree_faults(&tree, "r", &committed), Vec::<String>::new());
    }

    #[test]
    fn an_altered_missing_extra_or_unexecutable_file_is_a_fault() {
        let scratch = Scratch::new("dist-tree-faults");
        let (committed, tree) = extracted(&scratch, "r");
        let dir = tree.join("r");

        fs::write(dir.join("LICENSE"), "changed").unwrap();
        assert!(tree_faults(&tree, "r", &committed)[0].contains("LICENSE differs"));
        fs::write(dir.join("LICENSE"), "committed LICENSE").unwrap();

        fs::remove_file(dir.join("README.md")).unwrap();
        assert!(tree_faults(&tree, "r", &committed)[0].contains("omits README.md"));
        fs::write(dir.join("README.md"), "committed README.md").unwrap();

        fs::write(dir.join("extra"), "").unwrap();
        assert!(tree_faults(&tree, "r", &committed)[0].contains("extra entry extra"));
        fs::remove_file(dir.join("extra")).unwrap();

        fs::set_permissions(dir.join(EXECUTABLE), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(tree_faults(&tree, "r", &committed)[0].contains("not executable"));
        fs::set_permissions(dir.join(EXECUTABLE), fs::Permissions::from_mode(0o755)).unwrap();

        fs::create_dir(tree.join("second")).unwrap();
        assert!(tree_faults(&tree, "r", &committed)[0].contains("top level"));
    }

    #[test]
    fn a_symlink_in_place_of_a_file_is_a_fault() {
        let scratch = Scratch::new("dist-tree-link");
        let (committed, tree) = extracted(&scratch, "r");
        let readme = tree.join("r/README.md");
        fs::remove_file(&readme).unwrap();
        std::os::unix::fs::symlink(committed.join("README.md"), &readme).unwrap();

        assert!(tree_faults(&tree, "r", &committed)[0].contains("not a regular file"));
    }

    #[test]
    fn the_candidate_and_the_stable_version_follow_the_manifest() {
        let manifest = |v: &str| format!("[workspace.package]\nversion = \"{v}\"\n");

        assert_eq!(
            versions(&manifest("1.2.3")).unwrap(),
            ("1.2.3-rc.1".to_owned(), "1.2.3".to_owned())
        );
        assert_eq!(versions(&manifest("1.2.3-rc.4")).unwrap().1, "1.2.3");
        assert!(versions("[workspace]\n").is_err());
    }

    #[test]
    fn the_host_target_is_the_native_release_target() {
        assert_eq!(
            host_target("linux", "x86_64"),
            Ok("x86_64-unknown-linux-musl")
        );
        assert_eq!(host_target("macos", "aarch64"), Ok("aarch64-apple-darwin"));
        assert!(host_target("windows", "x86_64").is_err());
    }
}
