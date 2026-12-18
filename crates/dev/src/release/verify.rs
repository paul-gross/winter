//! `cargo dev release verify <tag>`: judges a published release from outside, for the run that announced it.
//!
//! It compares GitHub's list of uploaded assets and the distribution manifest's own list with the expected set,
//! downloads every expected asset from its public URL, and checks the archives' digests and every asset's
//! provenance. Every failure is one line, `release-verify: <check>: <repository> <tag>: <asset>: <detail>`. Only
//! when there is none does stdout get the digest of each target's archive, as one JSON object. Nothing is written
//! to the release.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Env, cargo_metadata, gh, parse_tag, release_repository, variable};
use crate::architecture::CLI;

/// The targets of `wctx:release-runtime-baseline`, each released as one archive with a checksum file.
const TARGETS: [&str; 4] = [
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-musl",
];

const CHECKSUMS: &str = "sha256.sum";
const FORMULA: &str = "winter-workspace.rb";

/// The distribution manifest, which lists every asset but itself.
const MANIFEST: &str = "dist-manifest.json";

/// The workflow whose announcement attests the assets.
const WORKFLOW: &str = ".github/workflows/release.yml";

/// Where a failure that concerns the whole release is reported, in place of an asset.
const RELEASE: &str = "release";

/// The downloaded assets by name.
type Assets = BTreeMap<String, Vec<u8>>;

/// The release under judgement, and the run that announced it.
struct Announcement {
    /// `owner/repo`, in lower case.
    repository: String,
    tag: String,
    /// The tagged commit.
    commit: String,
    /// The id of the workflow run, the same for each of its attempts.
    run: String,
}

/// The failures found so far, each with its check and the asset at fault.
#[derive(Default)]
struct Failures(Vec<(&'static str, String, String)>);

impl Failures {
    fn add(&mut self, check: &'static str, asset: &str, detail: impl Into<String>) {
        self.0.push((check, asset.to_owned(), detail.into()));
    }
}

/// Verifies the published release of `tag`. Returns 0 with the digests on `out`, or 1 with the failures on `err`.
pub(in super::super) fn verify(
    tag: &str,
    cargo: &Path,
    env: Env,
    root: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let mut report = |check: &str, subject: &str, detail: &str| {
        let detail = detail.trim().replace('\n', "\\n").replace('\r', "\\r");
        let _ = writeln!(err, "release-verify: {check}: {subject}: {detail}");
    };
    let announcement = match announcement(tag, cargo, env, root) {
        Ok(announcement) => announcement,
        Err(e) => {
            report("announcement", tag, &e);
            return 1;
        }
    };
    let release = format!("{} {tag}", announcement.repository);
    let scratch = match tempfile::tempdir() {
        Ok(scratch) => scratch,
        Err(e) => {
            report("scratch", &release, &e.to_string());
            return 1;
        }
    };
    match judge(&announcement, scratch.path()) {
        Ok(digests) => match writeln!(out, "{}", serde_json::json!(digests)) {
            Ok(()) => 0,
            Err(e) => {
                report(
                    "result",
                    &release,
                    &format!("cannot write the digests: {e}"),
                );
                1
            }
        },
        Err(failures) => {
            for (check, asset, detail) in failures.0 {
                report(check, &format!("{release}: {asset}"), &detail);
            }
            1
        }
    }
}

/// The release this workflow run announced for `tag`, from the same tag push the release check judges.
fn announcement(tag: &str, cargo: &Path, env: Env, root: &Path) -> Result<Announcement, String> {
    let version = parse_tag(tag).ok_or("the tag is not vX.Y.Z or vX.Y.Z-rc.N")?;
    let metadata = cargo_metadata(cargo, root)?;
    let repository = release_repository(tag, &version, &metadata, env)?;
    let commit = variable(env, "GITHUB_SHA")?;
    let run = variable(env, "GITHUB_RUN_ID")?;
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("GITHUB_SHA is `{commit}`, not a commit"));
    }
    if !run.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("GITHUB_RUN_ID is `{run}`, not a run"));
    }
    Ok(Announcement {
        repository,
        tag: tag.to_owned(),
        commit,
        run,
    })
}

/// The digest of each target's archive, when every check passes.
fn judge(
    announcement: &Announcement,
    scratch: &Path,
) -> Result<BTreeMap<&'static str, String>, Failures> {
    let mut failures = Failures::default();
    match announcement.uploaded(&mut failures) {
        Ok(uploaded) => compare_names(
            "inventory",
            "the uploaded assets",
            &expected_assets(),
            &uploaded,
            &mut failures,
        ),
        Err(e) => failures.add("inventory", RELEASE, e),
    }

    let mut assets = Assets::new();
    for name in expected_assets() {
        let file = scratch.join(&name);
        match announcement.download(&name, &file) {
            Ok(bytes) => {
                if let Err(e) = announcement.attested(&file) {
                    failures.add("attestation", &name, e);
                }
                assets.insert(name, bytes);
            }
            Err(e) => failures.add("download", &name, e),
        }
    }

    // A failed download is already reported, so each check below judges what there is.
    if let Some(manifest) = assets.get(MANIFEST) {
        match manifest_names(manifest) {
            Ok(listed) => {
                let mut expected = expected_assets();
                expected.remove(MANIFEST);
                compare_names("manifest", MANIFEST, &expected, &listed, &mut failures);
            }
            Err(e) => failures.add("manifest", MANIFEST, e),
        }
    }
    let digests: BTreeMap<&str, String> = TARGETS
        .into_iter()
        .filter_map(|target| Some((target, sha256(assets.get(&archive(target))?))))
        .collect();
    checksums(&digests, &assets, &mut failures);
    if let Some(formula) = assets.get(FORMULA) {
        let formula = String::from_utf8_lossy(formula);
        for detail in formula_faults(&formula, &announcement.download_base(), &digests) {
            failures.add("formula", FORMULA, detail);
        }
    }

    if failures.0.is_empty() {
        Ok(digests)
    } else {
        Err(failures)
    }
}

impl Announcement {
    fn url(&self) -> String {
        format!("https://github.com/{}", self.repository)
    }

    /// What the public URL of every asset starts with.
    fn download_base(&self) -> String {
        format!("{}/releases/download/{}/", self.url(), self.tag)
    }

    /// The names of every asset GitHub holds for the release. One that is not uploaded whole is a failure of its own.
    fn uploaded(&self, failures: &mut Failures) -> Result<Vec<String>, String> {
        let releases = format!("repos/{}/releases", self.repository);
        let found = gh(".", &format!("{releases}/tags/{}", self.tag))?;
        let [release] = found.as_slice() else {
            return Err("GitHub did not answer with one release".to_owned());
        };
        if release["tag_name"].as_str() != Some(&self.tag) {
            return Err(format!("GitHub answered with {}", release["tag_name"]));
        }
        let id = release["id"].as_u64().ok_or("the release has no id")?;
        let mut names = Vec::new();
        for page in gh(".", &format!("{releases}/{id}/assets?per_page=100"))? {
            for asset in page.as_array().ok_or("a page of assets is not a list")? {
                let name = asset["name"].as_str().ok_or("an asset has no name")?;
                if asset["state"].as_str() != Some("uploaded") {
                    let detail = format!("its upload is in state {}", asset["state"]);
                    failures.add("inventory", name, detail);
                }
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// The bytes behind the public URL of `name`, saved to `file`. Takes no credentials or user configuration.
    fn download(&self, name: &str, file: &Path) -> Result<Vec<u8>, String> {
        let url = format!("{}{name}", self.download_base());
        let options = "--disable --fail --silent --show-error --location --proto =https \
                       --proto-redir =https --retry 3 --connect-timeout 30 --max-time 300 --output";
        run(Command::new("curl")
            .args(options.split_whitespace())
            .arg(file)
            .arg(&url))
        .map_err(|e| format!("{url}: {e}"))?;
        fs::read(file).map_err(|e| format!("cannot read the download of {url}: {e}"))
    }

    /// The asset in `file` has a verified attestation by this announcement. The same bytes may carry others, so
    /// one must match in full.
    fn attested(&self, file: &Path) -> Result<(), String> {
        let output = run(Command::new("gh")
            .args(["attestation", "verify"])
            .arg(file)
            .args(["--hostname", "github.com", "--format", "json"])
            .args(["--repo", &self.repository]))?;
        let verified: Value = serde_json::from_slice(&output)
            .map_err(|e| format!("cannot read the answer of gh: {e}"))?;
        let certificates: Vec<&Value> = verified
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| &entry["verificationResult"]["signature"]["certificate"])
            .collect();
        if certificates.is_empty() {
            return Err("no verified attestation".to_owned());
        }
        // The least faulty attestation is the one worth reporting.
        let faults = certificates
            .into_iter()
            .map(|certificate| self.certificate_faults(certificate))
            .min_by_key(Vec::len)
            .unwrap_or_default();
        if faults.is_empty() {
            Ok(())
        } else {
            Err(faults.join("; "))
        }
    }

    /// Every claim of an attestation's certificate that is not this announcement's. GitHub keeps the case of a
    /// repository's name, which is otherwise insignificant.
    fn certificate_faults(&self, certificate: &Value) -> Vec<String> {
        let url = self.url();
        let tag = format!("refs/tags/{}", self.tag);
        let attempts = format!("{url}/actions/runs/{}/attempts/", self.run);
        let claim = |name: &str| certificate[name].as_str().unwrap_or_default();
        let same = |found: &str, expected: &str| found.eq_ignore_ascii_case(expected);
        let of_run = |found: &str| {
            found
                .get(..attempts.len())
                .is_some_and(|start| same(start, &attempts))
        };
        [
            (
                "sourceRepositoryURI",
                same(claim("sourceRepositoryURI"), &url),
                url.clone(),
            ),
            (
                "sourceRepositoryDigest",
                same(claim("sourceRepositoryDigest"), &self.commit),
                self.commit.clone(),
            ),
            (
                "sourceRepositoryRef",
                claim("sourceRepositoryRef") == tag,
                tag.clone(),
            ),
            (
                "buildSignerURI",
                same(claim("buildSignerURI"), &format!("{url}/{WORKFLOW}@{tag}")),
                format!("{url}/{WORKFLOW}@{tag}"),
            ),
            (
                "runInvocationURI",
                of_run(claim("runInvocationURI")),
                attempts.clone(),
            ),
        ]
        .into_iter()
        .filter(|(_, matches, _)| !matches)
        .map(|(name, _, expected)| {
            format!(
                "the attested {name} is {}, not {expected}",
                certificate[name]
            )
        })
        .collect()
    }
}

/// The stdout of a program that must succeed.
fn run(command: &mut Command) -> Result<Vec<u8>, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{program}: {}: {}", output.status, stderr.trim()));
    }
    Ok(output.stdout)
}

fn archive(target: &str) -> String {
    format!("{CLI}-{target}.tar.xz")
}

/// Every asset of a complete release.
fn expected_assets() -> BTreeSet<String> {
    TARGETS
        .into_iter()
        .map(archive)
        .flat_map(|archive| [format!("{archive}.sha256"), archive])
        .chain([CHECKSUMS, FORMULA, MANIFEST].map(str::to_owned))
        .collect()
}

/// Names each asset that `found`, the names in `list`, lacks, repeats or adds to `expected`.
fn compare_names(
    check: &'static str,
    list: &str,
    expected: &BTreeSet<String>,
    found: &[String],
    failures: &mut Failures,
) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for name in found {
        *counts.entry(name).or_default() += 1;
    }
    for name in expected {
        match counts.remove(name.as_str()) {
            Some(1) => {}
            None => failures.add(check, name, format!("missing from {list}")),
            Some(n) => failures.add(check, name, format!("listed {n} times in {list}")),
        }
    }
    for name in counts.keys() {
        failures.add(check, name, format!("unexpected in {list}"));
    }
}

/// The assets a distribution manifest lists.
fn manifest_names(manifest: &[u8]) -> Result<Vec<String>, String> {
    let manifest: Value =
        serde_json::from_slice(manifest).map_err(|e| format!("cannot read it as JSON: {e}"))?;
    let artifacts = manifest["artifacts"]
        .as_object()
        .ok_or("it has no artifacts")?;
    Ok(artifacts.keys().cloned().collect())
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Each archive's digest is the one in its own checksum file and in its one line of the release's.
fn checksums(digests: &BTreeMap<&str, String>, assets: &Assets, failures: &mut Failures) {
    let text = |name: &str| assets.get(name).map(|bytes| String::from_utf8_lossy(bytes));
    let aggregate = text(CHECKSUMS);
    for (target, digest) in digests {
        let archive = archive(target);
        let sidecar = format!("{archive}.sha256");
        if let Some(recorded) = text(&sidecar) {
            let recorded = recorded.get(..64).unwrap_or(&recorded);
            if recorded != digest {
                failures.add(
                    "checksum",
                    &archive,
                    format!("its SHA-256 is {digest} but {sidecar} says `{recorded}`"),
                );
            }
        }
        if let Some(aggregate) = &aggregate {
            let recorded: Vec<&str> = aggregate
                .lines()
                .filter_map(|line| line.split_once(char::is_whitespace))
                .filter(|(_, name)| name.trim().trim_start_matches('*') == archive)
                .map(|(recorded, _)| recorded)
                .collect();
            if recorded != [digest] {
                failures.add(
                    "checksum",
                    &archive,
                    format!("its SHA-256 is {digest} but {CHECKSUMS} says {recorded:?}"),
                );
            }
        }
    }
}

/// What is wrong with the downloads a formula names: they are the archives of this release, each once and
/// followed by its digest. An archive without a digest failed to download and is not judged.
fn formula_faults(formula: &str, base: &str, digests: &BTreeMap<&str, String>) -> Vec<String> {
    let quoted = |line: &str, key: &str| {
        let value = line.trim().strip_prefix(key)?.trim();
        Some(value.trim_matches('"').to_owned())
    };
    let mut downloads: Vec<(String, Option<String>)> = Vec::new();
    for line in formula.lines() {
        if let Some(url) = quoted(line, "url ") {
            downloads.push((url, None));
        } else if let Some(sum) = quoted(line, "sha256 ")
            && let Some((_, recorded)) = downloads.last_mut()
        {
            *recorded = Some(sum);
        }
    }
    let mut faults = Vec::new();
    let mut named: BTreeMap<&str, usize> = BTreeMap::new();
    for (url, recorded) in &downloads {
        let target = url
            .get(..base.len())
            .filter(|start| start.eq_ignore_ascii_case(base))
            .and_then(|_| {
                TARGETS
                    .into_iter()
                    .find(|t| url[base.len()..] == archive(t))
            });
        let Some(target) = target else {
            faults.push(format!("{url} is not an archive under {base}"));
            continue;
        };
        *named.entry(target).or_default() += 1;
        let recorded = recorded.as_deref().unwrap_or_default();
        if let Some(digest) = digests.get(target)
            && digest != recorded
        {
            faults.push(format!(
                "the SHA-256 of {url} is {digest} but the formula says `{recorded}`"
            ));
        }
    }
    for target in TARGETS {
        let count = named.get(target).copied().unwrap_or_default();
        if count != 1 {
            faults.push(format!("it names {} {count} times", archive(target)));
        }
    }
    faults
}
