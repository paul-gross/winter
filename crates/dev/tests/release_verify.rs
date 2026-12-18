//! `cargo dev release verify`, run on a scratch checkout with a fixture push event, a stand-in `gh` and a stand-in
//! `curl` that serves only the files of the tree. Only the toolchain's own `cargo` is real, reading the scratch
//! manifest offline.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use winter_workspace_test_support::{Exit, TempTree, invoke};

const OFFICIAL: &str = "c5xlabs/winter-workspace";
const FORK: &str = "Example/Workspace-Fork";
const CANDIDATE: &str = "v0.1.0-rc.1";
const STABLE: &str = "v0.1.0";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const RUN: &str = "4711";

const TARGETS: [&str; 4] = [
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-musl",
];
const LINUX: &str = "winter-workspace-x86_64-unknown-linux-musl.tar.xz";
const MANIFEST: &str = "dist-manifest.json";
const FORMULA: &str = "winter-workspace.rb";

fn archive(target: &str) -> String {
    format!("winter-workspace-{target}.tar.xz")
}

fn content(target: &str) -> String {
    format!("the {target} archive\n")
}

fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

/// The eleven uploads of a release.
fn uploads() -> Vec<String> {
    let mut names: Vec<String> = TARGETS
        .iter()
        .flat_map(|target| [archive(target), format!("{}.sha256", archive(target))])
        .collect();
    names.extend(["sha256.sum", FORMULA, MANIFEST].map(str::to_owned));
    names
}

/// A published release and the checkout of the run that announced it.
struct Published {
    tree: TempTree,
    repository: String,
    tag: String,
    sha: String,
    run: String,
}

impl Published {
    /// A complete release of `tag` at `repository`.
    fn new(repository: &str, fork: bool, tag: &str) -> Self {
        let release = Published {
            tree: TempTree::new().expect("a tree"),
            repository: repository.to_owned(),
            tag: tag.to_owned(),
            sha: COMMIT.to_owned(),
            run: RUN.to_owned(),
        };
        release.checkout(fork);
        release.stand_ins();

        let mut checksums = String::new();
        let mut formula = format!("  homepage \"https://github.com/{repository}\"\n");
        for target in TARGETS {
            let (name, text) = (archive(target), content(target));
            let line = format!("{} *{name}\n", sha256(&text));
            release.serve(&name, &text);
            release.serve(&format!("{name}.sha256"), &line);
            checksums.push_str(&line);
            formula.push_str(&format!(
                "    url \"https://github.com/{repository}/releases/download/{tag}/{name}\"\n    \
                 sha256 \"{}\"\n",
                sha256(&text)
            ));
        }
        release.serve("sha256.sum", &checksums);
        release.serve(FORMULA, &formula);
        release.manifest(&uploads()[..10]);
        release.write(
            &release.api(&format!("releases/tags/{tag}")),
            &json!({"id": 7, "tag_name": tag}).to_string(),
        );
        release.inventory(&uploads());
        for name in uploads() {
            release.attest(&name, &[release.certificate()]);
        }
        release
    }

    fn official() -> Self {
        Self::new(OFFICIAL, false, CANDIDATE)
    }

    fn checkout(&self, fork: bool) {
        let version = self.tag.trim_start_matches('v');
        self.write(
            "workspace/Cargo.toml",
            &format!(
                "[package]\nname = \"winter-workspace\"\nversion = \"{version}\"\nedition = \"2024\"\n\
                 repository = \"https://github.com/{}\"\n",
                self.repository
            ),
        );
        self.write("workspace/src/lib.rs", "");
        self.write(
            "tmp/event.json",
            &json!({
                "ref": format!("refs/tags/{}", self.tag),
                "repository": {"full_name": self.repository, "fork": fork, "private": false},
            })
            .to_string(),
        );
    }

    /// `gh` answers an API path or an attested file, and `curl` a URL, from the file kept for it; what has no file
    /// fails, and so does an API path with a `.fail` file beside it, after its answer.
    fn stand_ins(&self) {
        let root = self.tree.root().display();
        let gh = format!(
            r#"#!/bin/sh
echo "$*" >> '{root}/calls/gh'
for last; do :; done
case "$1 $2" in
"api --hostname") file='{root}/bin/api/'$(echo "$last" | tr '/?' '__') ;;
"attestation verify") file='{root}/bin/attested/'$(basename "$3") ;;
*) exit 2 ;;
esac
[ -f "$file" ] || {{ echo 'HTTP 404: Not Found' >&2; exit 1; }}
cat "$file"
[ ! -f "$file.fail" ] || {{ echo 'HTTP 502' >&2; exit 1; }}
"#
        );
        let curl = format!(
            r#"#!/bin/sh
echo "$*" >> '{root}/calls/curl'
for url; do [ "$previous" = --output ] && out=$url; previous=$url; done
file='{root}/bin/served/'$(echo "$url" | tr '/:' '__')
[ -f "$file" ] || {{ echo 'curl: (22) The requested URL returned error: 404' >&2; exit 22; }}
cat "$file" > "$out"
"#
        );
        for (name, text) in [("gh", gh), ("curl", curl)] {
            let path = self.tree.root().join("bin").join(name);
            self.tree.executable(&path, &text).unwrap();
        }
    }

    fn path(&self, file: &str) -> PathBuf {
        self.tree.root().join(file)
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.path(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The file answering the API's `path` under the repository.
    fn api(&self, path: &str) -> String {
        let path = format!("repos/{}/{path}", self.repository.to_lowercase());
        format!("bin/api/{}", path.replace(['/', '?'], "_"))
    }

    fn served(&self, name: &str) -> String {
        let repository = self.repository.to_lowercase();
        let url = format!(
            "https://github.com/{repository}/releases/download/{}/{name}",
            self.tag
        );
        format!("bin/served/{}", url.replace(['/', ':'], "_"))
    }

    fn serve(&self, name: &str, text: &str) {
        self.write(&self.served(name), text);
    }

    /// Serves `name` with `from` replaced by `to`.
    fn corrupt(&self, name: &str, from: &str, to: &str) {
        let text = std::fs::read_to_string(self.path(&self.served(name))).unwrap();
        assert!(text.contains(from), "{name}: {from}");
        self.serve(name, &text.replace(from, to));
    }

    fn manifest(&self, names: &[String]) {
        let artifacts: serde_json::Map<String, Value> = names
            .iter()
            .map(|name| (name.clone(), json!({"name": name})))
            .collect();
        self.serve(MANIFEST, &json!({"artifacts": artifacts}).to_string());
    }

    fn assets_api(&self) -> String {
        self.api("releases/7/assets?per_page=100")
    }

    /// GitHub lists `names`, over two pages.
    fn inventory(&self, names: &[String]) {
        let pages: String = names
            .chunks(names.len().div_ceil(2))
            .map(|page| {
                let page: Vec<Value> = page
                    .iter()
                    .map(|name| json!({"name": name, "state": "uploaded"}))
                    .collect();
                json!(page).to_string()
            })
            .collect();
        self.write(&self.assets_api(), &pages);
    }

    /// What the announcement's attestations claim.
    fn certificate(&self) -> Value {
        let url = format!("https://github.com/{}", self.repository);
        let tag = format!("refs/tags/{}", self.tag);
        json!({
            "sourceRepositoryURI": url,
            "sourceRepositoryDigest": COMMIT,
            "sourceRepositoryRef": tag,
            "buildSignerURI": format!("{url}/.github/workflows/release.yml@{tag}"),
            "runInvocationURI": format!("{url}/actions/runs/{RUN}/attempts/1"),
        })
    }

    fn attest(&self, name: &str, certificates: &[Value]) {
        let entries: Vec<Value> = certificates
            .iter()
            .map(|c| json!({"verificationResult": {"signature": {"certificate": c}}}))
            .collect();
        self.write(&format!("bin/attested/{name}"), &json!(entries).to_string());
    }

    /// The exit code, stdout, and the lines of stderr.
    fn run(&self) -> (Exit, String, Vec<String>) {
        let mut invocation = self
            .tree
            .invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace-dev")));
        invocation.args = ["release", "verify", &self.tag].map(Into::into).to_vec();
        let manifest_dir = self.path("workspace/crates/dev");
        std::fs::create_dir_all(&manifest_dir).unwrap();
        let cargo = std::env::var("CARGO").expect("cargo sets CARGO for the tests it runs");
        for (key, value) in [
            ("CARGO", cargo.as_str()),
            ("CARGO_MANIFEST_DIR", manifest_dir.to_str().unwrap()),
            ("GITHUB_EVENT_NAME", "push"),
            (
                "GITHUB_EVENT_PATH",
                self.path("tmp/event.json").to_str().unwrap(),
            ),
            ("GITHUB_REPOSITORY", &self.repository),
            ("GITHUB_SHA", &self.sha),
            ("GITHUB_RUN_ID", &self.run),
        ] {
            invocation.env.set(key, value);
        }
        let observed = invoke(invocation).expect("the verifier runs");
        self.assert_only_reads();
        (
            observed.exit,
            String::from_utf8(observed.stdout).unwrap(),
            String::from_utf8(observed.stderr)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect(),
        )
    }

    fn calls(&self, program: &str) -> Vec<String> {
        std::fs::read_to_string(self.path("calls").join(program))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Every call reads the event repository, and none can write to a release.
    fn assert_only_reads(&self) {
        let repository = self.repository.to_lowercase();
        for call in self.calls("gh") {
            let read = call.starts_with(&format!(
                "api --hostname github.com --paginate --jq . repos/{repository}/releases/"
            ));
            let verification = call.starts_with("attestation verify ")
                && call.ends_with(&format!(
                    " --hostname github.com --format json --repo {repository}"
                ));
            assert!(read || verification, "{call}");
        }
        for call in self.calls("curl") {
            let public = format!(
                " https://github.com/{repository}/releases/download/{}/",
                self.tag
            );
            assert!(
                call.starts_with("--disable --fail ") && call.contains(&public),
                "{call}"
            );
        }
    }

    fn passes(&self) {
        let (exit, out, report) = self.run();
        assert_eq!(report, Vec::<String>::new());
        assert_eq!(exit, Exit::Code(0));
        let expected: serde_json::Map<String, Value> = TARGETS
            .iter()
            .map(|target| ((*target).to_owned(), json!(sha256(&content(target)))))
            .collect();
        assert_eq!(out, format!("{}\n", Value::Object(expected)));
        assert_eq!(self.calls("curl").len(), 11);
        assert_eq!(self.calls("gh").len(), 2 + 11);
    }

    /// Fails with exactly `expected`, the check, asset and a part of the detail of each line, and no digests.
    fn fails(&self, expected: &[(&str, &str, &str)]) {
        let (exit, out, report) = self.run();
        assert_eq!(exit, Exit::Code(1), "{report:#?}");
        assert_eq!(out, "", "digests of a failed release");
        assert_eq!(report.len(), expected.len(), "{report:#?}");
        for (line, (check, asset, detail)) in report.iter().zip(expected) {
            let release = format!("{} {}", self.repository.to_lowercase(), self.tag);
            assert!(
                line.starts_with(&format!("release-verify: {check}: {release}: {asset}: "))
                    && line.contains(detail),
                "expected {check}: {asset}: {detail}, saw {line}"
            );
        }
    }
}

#[test]
fn a_complete_official_or_fork_release_yields_its_digests() {
    Published::new(OFFICIAL, false, CANDIDATE).passes();
    Published::new(OFFICIAL, false, STABLE).passes();
    Published::new(FORK, true, CANDIDATE).passes();
}

#[test]
fn an_upload_that_is_missing_extra_or_unfinished_fails() {
    let mut names = uploads();
    names.retain(|name| name != LINUX);
    let release = Published::official();
    release.inventory(&names);
    release.fails(&[("inventory", LINUX, "missing from the uploaded assets")]);

    // The manifest knows nothing of the extra upload and is otherwise correct.
    let mut names = uploads();
    names.push("extra.txt".to_owned());
    let release = Published::official();
    release.inventory(&names);
    release.fails(&[(
        "inventory",
        "extra.txt",
        "unexpected in the uploaded assets",
    )]);

    let release = Published::official();
    let pages = std::fs::read_to_string(release.path(&release.assets_api())).unwrap();
    let uploaded = json!({"name": LINUX, "state": "uploaded"}).to_string();
    assert!(pages.contains(&uploaded));
    release.write(
        &release.assets_api(),
        &pages.replace(&uploaded, &uploaded.replace("\"uploaded\"", "\"starter\"")),
    );
    release.fails(&[("inventory", LINUX, "in state \"starter\"")]);

    let mut names = uploads();
    names.push(LINUX.to_owned());
    let release = Published::official();
    release.inventory(&names);
    release.fails(&[("inventory", LINUX, "listed 2 times")]);
}

#[test]
fn an_inventory_that_cannot_be_read_whole_fails() {
    // The answer is complete, but the lookup reports a failure.
    let release = Published::official();
    release.write(&format!("{}.fail", release.assets_api()), "");
    release.fails(&[("inventory", "release", "HTTP 502")]);

    let release = Published::official();
    std::fs::remove_file(release.path(&release.assets_api())).unwrap();
    release.fails(&[("inventory", "release", "HTTP 404")]);

    for (answer, detail) in [
        ("[{\"name\"", "cannot read the answer"),
        ("{\"message\": \"Not Found\"}", "is not a list"),
    ] {
        let release = Published::official();
        release.write(&release.assets_api(), answer);
        release.fails(&[("inventory", "release", detail)]);
    }

    let release = Published::official();
    let lookup = release.api(&format!("releases/tags/{CANDIDATE}"));
    release.write(&lookup, "{\"id\": 7, \"tag_name\": \"v0.1.0-rc.2\"}");
    release.fails(&[("inventory", "release", "answered with \"v0.1.0-rc.2\"")]);
    std::fs::remove_file(release.path(&lookup)).unwrap();
    release.fails(&[("inventory", "release", "HTTP 404")]);
}

#[test]
fn an_asset_that_does_not_download_fails() {
    for name in uploads() {
        let release = Published::official();
        std::fs::remove_file(release.path(&release.served(&name))).unwrap();
        release.fails(&[("download", &name, "404")]);
    }
}

#[test]
fn a_manifest_that_disagrees_with_the_release_fails() {
    let mut names = uploads();
    names.retain(|name| name != LINUX && name != MANIFEST);
    let release = Published::official();
    release.manifest(&names);
    release.fails(&[("manifest", LINUX, "missing from dist-manifest.json")]);

    let release = Published::official();
    release.manifest(&uploads());
    release.fails(&[("manifest", MANIFEST, "unexpected in dist-manifest.json")]);

    for (text, detail) in [("{", "as JSON"), ("{}", "no artifacts")] {
        let release = Published::official();
        release.serve(MANIFEST, text);
        release.fails(&[("manifest", MANIFEST, detail)]);
    }
}

#[test]
fn bytes_that_differ_from_either_checksum_source_or_the_formula_fail() {
    let digest = sha256(&content("x86_64-unknown-linux-musl"));
    let wrong = "0".repeat(64);

    let release = Published::official();
    release.serve(LINUX, "other bytes");
    release.fails(&[
        ("checksum", LINUX, ".sha256 says"),
        ("checksum", LINUX, "sha256.sum says"),
        ("formula", FORMULA, "the formula says"),
    ]);

    let release = Published::official();
    release.corrupt(&format!("{LINUX}.sha256"), &digest, &wrong);
    release.fails(&[("checksum", LINUX, &format!(".sha256 says `{wrong}`"))]);

    for (from, to) in [
        (digest.clone(), wrong.clone()),
        (LINUX.to_owned(), "other.tar.xz".to_owned()),
        (
            format!("{digest} *{LINUX}\n"),
            format!("{digest} *{LINUX}\n").repeat(2),
        ),
    ] {
        let release = Published::official();
        release.corrupt("sha256.sum", &from, &to);
        release.fails(&[("checksum", LINUX, "sha256.sum says")]);
    }

    let release = Published::official();
    release.corrupt(FORMULA, &digest, &wrong);
    release.fails(&[("formula", FORMULA, "the formula says")]);
}

#[test]
fn a_formula_that_names_other_downloads_fails() {
    // A fork's formula pointing at the official release, whose digests are the same.
    let release = Published::new(FORK, true, CANDIDATE);
    release.corrupt(
        FORMULA,
        &format!("{FORK}/releases/download/{CANDIDATE}/{LINUX}"),
        &format!("{OFFICIAL}/releases/download/{CANDIDATE}/{LINUX}"),
    );
    release.fails(&[
        ("formula", FORMULA, &format!("{OFFICIAL}/releases")),
        ("formula", FORMULA, &format!("names {LINUX} 0 times")),
    ]);

    // Another tag, and another repository whose name is as long as this one's.
    let base = format!("{OFFICIAL}/releases/download");
    for other in [
        format!("{base}/v0.0.9/{LINUX}"),
        format!("{base}/v0.1.0-rc.2/{LINUX}"),
        format!("x5xlabs/winter-workspace/releases/download/{CANDIDATE}/{LINUX}"),
    ] {
        let release = Published::official();
        release.corrupt(FORMULA, &format!("{base}/{CANDIDATE}/{LINUX}"), &other);
        release.fails(&[
            ("formula", FORMULA, "is not an archive under"),
            ("formula", FORMULA, &format!("names {LINUX} 0 times")),
        ]);
    }

    let release = Published::official();
    release.corrupt(FORMULA, LINUX, &archive("aarch64-apple-darwin"));
    release.fails(&[
        ("formula", FORMULA, "the formula says"),
        ("formula", FORMULA, "aarch64-apple-darwin.tar.xz 2 times"),
        ("formula", FORMULA, &format!("names {LINUX} 0 times")),
    ]);
}

#[test]
fn every_asset_needs_provenance() {
    for name in uploads() {
        let release = Published::official();
        std::fs::remove_file(release.path(&format!("bin/attested/{name}"))).unwrap();
        release.fails(&[("attestation", &name, "HTTP 404")]);

        release.attest(&name, &[]);
        release.fails(&[("attestation", &name, "no verified attestation")]);
    }
}

/// The bytes are the release's own in every case.
#[test]
fn provenance_of_another_source_or_run_fails() {
    let url = format!("https://github.com/{OFFICIAL}");
    for (claim, value) in [
        ("sourceRepositoryURI", format!("https://github.com/{FORK}")),
        ("sourceRepositoryDigest", "f".repeat(40)),
        ("sourceRepositoryRef", "refs/tags/v0.1.0-rc.2".to_owned()),
        (
            "buildSignerURI",
            format!("{url}/.github/workflows/check.yml@refs/tags/{CANDIDATE}"),
        ),
        (
            "runInvocationURI",
            format!("{url}/actions/runs/{RUN}2/attempts/1"),
        ),
        (
            "runInvocationURI",
            format!("https://github.com/{FORK}/actions/runs/{RUN}/attempts/1"),
        ),
    ] {
        let release = Published::official();
        let mut certificate = release.certificate();
        certificate[claim] = json!(value);
        release.attest(MANIFEST, &[certificate.clone()]);
        release.fails(&[("attestation", MANIFEST, &format!("the attested {claim} is"))]);

        // Beside the announcement's own attestation, another of the same bytes does no harm.
        release.attest(MANIFEST, &[certificate, release.certificate()]);
        let (exit, _, report) = release.run();
        assert_eq!(exit, Exit::Code(0), "{report:#?}");
    }

    // Two attestations do not add up to one.
    let release = Published::official();
    let (mut commit, mut run) = (release.certificate(), release.certificate());
    commit["sourceRepositoryDigest"] = json!("f".repeat(40));
    run["runInvocationURI"] = json!(format!("{url}/actions/runs/1/attempts/1"));
    release.attest(LINUX, &[commit, run]);
    release.fails(&[("attestation", LINUX, "the attested")]);

    // A later attempt of the announcing run is still that run.
    let mut certificate = release.certificate();
    certificate["runInvocationURI"] = json!(format!("{url}/actions/runs/{RUN}/attempts/2"));
    release.attest(LINUX, &[certificate]);
    assert_eq!(release.run().0, Exit::Code(0));
}

#[test]
fn a_run_that_announced_no_release_asks_for_nothing() {
    let mut cases = Vec::new();
    let mut malformed = Published::official();
    malformed.tag = "v0.1".to_owned();
    cases.push((malformed, "the tag is not"));
    let mut sha = Published::official();
    sha.sha = "main".to_owned();
    cases.push((sha, "GITHUB_SHA is `main`"));
    let mut run = Published::official();
    run.run = String::new();
    cases.push((run, "GITHUB_RUN_ID is not set"));
    let mut run = Published::official();
    run.run = "47x".to_owned();
    cases.push((run, "GITHUB_RUN_ID is `47x`"));
    cases.push((
        Published::new("paul-gross/winter", false, CANDIDATE),
        "never publishes",
    ));
    cases.push((Published::new(FORK, true, STABLE), "candidates only"));

    for (release, detail) in cases {
        let (exit, out, report) = release.run();
        assert_eq!(exit, Exit::Code(1), "{detail}");
        assert_eq!(out, "", "{detail}");
        assert!(
            report.len() == 1
                && report[0].starts_with("release-verify: announcement: ")
                && report[0].contains(detail),
            "expected {detail}, saw {report:#?}"
        );
        assert!(release.calls("gh").is_empty() && release.calls("curl").is_empty());
    }
}
