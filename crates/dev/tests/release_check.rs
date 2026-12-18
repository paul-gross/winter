//! `cargo dev release check`, run as each release workflow runs it, on a scratch checkout with a fixture push event
//! and a stand-in `gh`. Only git, on the scratch history, and the toolchain's own `cargo`, reading the scratch manifests
//! offline, are real.

use std::path::{Path, PathBuf};

use winter_workspace_dev::dist::{PLAN_BLOCKED, PLAN_CLEARED, PLAN_MARKER};
use winter_workspace_test_support::{CommitSpec, Exit, Git, TempTree, invoke, set_mode};

/// The workflows that call the check: before any build, and before the announcement.
const BOUNDARIES: [&str; 2] = ["release-check-plan", "release-check"];

const OFFICIAL: &str = "c5xlabs/winter-workspace";
const FORK: &str = "Example/Workspace-Fork";
const CANDIDATE: &str = "v0.1.0-rc.1";
const STABLE: &str = "v0.1.0";

const JOBS: &str = r#"[dist]
plan-jobs = ["./release-check-plan"]
publish-jobs = ["./release-check", "./release-smoke", "./release-formula"]
post-announce-jobs = ["./release-verify", "./release-body"]
"#;

fn workflow(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/workflows")
        .join(format!("{name}.yml"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The driver arguments of the one `cargo dev` line of a workflow, for `tag`.
fn driver_arguments(name: &str, tag: &str) -> Vec<String> {
    let text = workflow(name);
    let calls: Vec<_> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- run: cargo dev "))
        .collect();
    assert_eq!(calls.len(), 1, "{name}: {calls:?}");
    calls[0]
        .split(' ')
        .map(|word| if word == "\"$TAG\"" { tag } else { word }.to_owned())
        .collect()
}

fn releases_path(repository: &str) -> String {
    format!("repos/{}/releases?per_page=100", repository.to_lowercase())
}

fn runs_path(repository: &str, tag: &str) -> String {
    format!(
        "repos/{repository}/actions/workflows/release.yml/runs?event=push&branch={tag}&per_page=100"
    )
}

/// A scratch checkout prepared for one tag, and the event of its push.
struct Release {
    tree: TempTree,
    tag: String,
    /// `github.repository`.
    repository: String,
    event_name: &'static str,
}

impl Release {
    /// Everything right for `tag` at `repository`, which is public.
    fn new(repository: &str, fork: bool, tag: &str) -> Self {
        let release = Release {
            tree: TempTree::new().expect("a tree"),
            tag: tag.to_owned(),
            repository: repository.to_owned(),
            event_name: "push",
        };
        release.manifests(
            tag.trim_start_matches('v'),
            &format!("https://github.com/{repository}"),
        );
        release.write("dist-workspace.toml", JOBS);
        release.write(
            "CHANGELOG.md",
            "# Changelog\n\n## 0.1.0\n\n### Added\n\nFirst.\n",
        );
        release.flags(&format!("\"fork\": {fork}, \"private\": false"));
        release.releases(&[("v0.0.9", false, false), ("v0.1.0-rc.10", false, true)]);
        let root = release.tree.root().display();
        release
            .tree
            .executable(
                &release.tree.root().join("bin/gh"),
                &format!(
                    "#!/bin/sh\necho \"$*\" >> '{root}/calls/gh'\n\
                     for path; do :; done\n\
                     [ ! -f '{root}/github/failure' ] || {{ cat '{root}/github/failure' >&2; exit 1; }}\n\
                     cat \"{root}/github/$path\"\n"
                ),
            )
            .unwrap();
        release
    }

    fn path(&self, file: &str) -> PathBuf {
        self.tree.workspace_dir().join(file)
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.path(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// What GitHub answers for `path`, already filtered: one JSON value a line. It fails for any other path.
    fn answers(&self, path: &str, records: &[String]) {
        self.write(&format!("../github/{path}"), &records.join("\n"));
    }

    /// The releases of the event repository: tag, draft and prerelease.
    fn releases(&self, releases: &[(&str, bool, bool)]) {
        let records: Vec<_> = releases
            .iter()
            .map(|(tag, draft, prerelease)| {
                format!(r#"{{"draft":{draft},"prerelease":{prerelease},"tag_name":"{tag}"}}"#)
            })
            .collect();
        self.answers(&releases_path(&self.repository), &records);
    }

    fn remove(&self, file: &str) {
        std::fs::remove_file(self.path(file)).unwrap();
    }

    fn manifests(&self, version: &str, url: &str) {
        self.write(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"crates/cli\", \"crates/core\"]\nresolver = \"3\"\n\n\
                 [workspace.package]\nversion = \"{version}\"\nrepository = \"{url}\"\n"
            ),
        );
        for (directory, name) in [
            ("cli", "winter-workspace"),
            ("core", "winter-workspace-core"),
        ] {
            self.write(
                &format!("crates/{directory}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"{name}\"\nedition = \"2024\"\n\
                     version.workspace = true\nrepository.workspace = true\n"
                ),
            );
            self.write(&format!("crates/{directory}/src/lib.rs"), "");
        }
    }

    /// The push event, whose repository has the members `flags`.
    fn flags(&self, flags: &str) {
        let separator = if flags.is_empty() { "" } else { ", " };
        self.write(
            "../tmp/event.json",
            &format!(
                "{{\"ref\": \"refs/tags/{}\", \"repository\": {{\"full_name\": \"{}\"{separator}{flags}}}}}",
                self.tag, self.repository
            ),
        );
    }

    /// The failures at `boundary` and the calls `gh` got.
    fn run(&self, boundary: &str) -> (Vec<String>, String) {
        let calls = self.tree.root().join("calls/gh");
        let _ = std::fs::remove_file(&calls);
        let mut invocation = self
            .tree
            .invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace-dev")));
        invocation.args = driver_arguments(boundary, &self.tag)
            .into_iter()
            .map(Into::into)
            .collect();
        let cargo = std::env::var("CARGO").expect("cargo sets CARGO for the tests it runs");
        for (key, value) in [
            ("CARGO", cargo.as_str()),
            (
                "CARGO_MANIFEST_DIR",
                self.path("crates/cli").to_str().unwrap(),
            ),
            ("GITHUB_EVENT_NAME", self.event_name),
            (
                "GITHUB_EVENT_PATH",
                self.path("../tmp/event.json").to_str().unwrap(),
            ),
            ("GITHUB_REPOSITORY", &self.repository),
        ] {
            invocation.env.set(key, value);
        }
        let observed = invoke(invocation).expect("the check runs");
        let report = String::from_utf8(observed.stderr).unwrap();
        assert!(observed.stdout.is_empty());
        let code = i32::from(!report.is_empty());
        assert_eq!(observed.exit, Exit::Code(code), "{report}");
        (
            report.lines().map(str::to_owned).collect(),
            std::fs::read_to_string(calls).unwrap_or_default(),
        )
    }

    fn passes(&self) {
        self.passes_asking(&[]);
    }

    /// Passes at both boundaries, having asked the event repository for its releases and then made the `further` calls.
    fn passes_asking(&self, further: &[String]) {
        let mut expected = vec![format!(
            "api --hostname github.com --paginate --jq .[] | {{tag_name, draft, prerelease}} {}",
            releases_path(&self.repository)
        )];
        expected.extend_from_slice(further);
        for boundary in BOUNDARIES {
            let (report, calls) = self.run(boundary);
            assert_eq!(report, Vec::<String>::new(), "{boundary}");
            assert_eq!(calls.lines().collect::<Vec<_>>(), expected, "{boundary}");
        }
    }

    /// Fails at both boundaries with exactly `expected`: the check of each line and a part of its detail.
    /// Answers whether GitHub was asked.
    fn fails(&self, expected: &[(&str, &str)]) -> bool {
        let mut asked = false;
        for boundary in BOUNDARIES {
            let (report, calls) = self.run(boundary);
            assert_eq!(report.len(), expected.len(), "{boundary}: {report:#?}");
            for (line, (check, detail)) in report.iter().zip(expected) {
                assert!(
                    line.starts_with(&format!("release-check: {check}: ")) && line.contains(detail),
                    "{boundary}: expected {check}: {detail}, saw {line}"
                );
            }
            asked = !calls.is_empty();
        }
        asked
    }

    /// Fails at both boundaries because of the repository alone, and asks GitHub about none.
    fn rejects_the_repository(&self, detail: &str) {
        assert!(!self.fails(&[("repository", detail)]), "GitHub was asked");
    }
}

#[test]
fn an_official_and_a_fork_candidate_pass() {
    Release::new(OFFICIAL, false, CANDIDATE).passes();
    Release::new("C5xLabs/Winter-Workspace", false, CANDIDATE).passes();
    Release::new(FORK, true, CANDIDATE).passes();

    let release = Release::new(FORK, true, CANDIDATE);
    release.manifests("0.1.0-rc.1", "HTTPS://GitHub.com/example/workspace-FORK");
    release.passes();
}

#[test]
fn a_repository_that_may_not_publish_is_rejected() {
    for fork in [false, true] {
        Release::new("paul-gross/winter", fork, CANDIDATE)
            .rejects_the_repository("paul-gross/winter never publishes");
    }
    Release::new(FORK, false, CANDIDATE).rejects_the_repository("nor a fork");
    Release::new(OFFICIAL, true, CANDIDATE).rejects_the_repository("is a fork");

    let private = Release::new(FORK, true, CANDIDATE);
    private.flags("\"fork\": true, \"private\": true");
    private.rejects_the_repository("is private");
}

#[test]
fn a_stable_tag_of_any_but_the_official_repository_is_rejected() {
    for (repository, detail) in [(OFFICIAL, "is a fork"), (FORK, "candidates only")] {
        Release::new(repository, true, STABLE).rejects_the_repository(detail);
    }
    let unknown = Release::new(OFFICIAL, false, STABLE);
    unknown.flags("\"private\": false");
    unknown.rejects_the_repository("repository.fork is missing");
}

/// The official checkout at a stable tag, and the history that led there.
struct Promotion {
    release: Release,
    /// The commit of each candidate tag, in order.
    candidates: Vec<(String, String)>,
}

impl Promotion {
    /// Candidates 1 to `count`, each one's source different, and an uncommitted promotion of the last one. Every
    /// candidate is released and verified.
    fn of(count: usize) -> Self {
        let mut promotion = Promotion {
            release: Release::new(OFFICIAL, false, STABLE),
            candidates: Vec::new(),
        };
        let repository = promotion.release.tree.workspace_dir();
        promotion
            .git()
            .run(&repository, &["init", "--quiet", "--initial-branch=main"])
            .unwrap();
        for n in 1..=count {
            let tag = format!("v0.1.0-rc.{n}");
            promotion.version(&tag[1..]);
            promotion
                .release
                .write("crates/core/src/lib.rs", &format!("// {n}\n"));
            let commit = promotion.commit(&tag);
            promotion.candidates.push((tag, commit));
        }
        for (tag, commit) in &promotion.candidates {
            promotion.runs(tag, &[run(tag, commit, "success")]);
        }
        let mut releases = vec![("v0.0.9", false, false)];
        releases.extend(
            promotion
                .candidates
                .iter()
                .map(|(tag, _)| (tag.as_str(), false, true)),
        );
        promotion.release.releases(&releases);
        promotion.version("0.1.0");
        promotion
    }

    fn git(&self) -> Git<'_> {
        Git::new(&self.release.tree).unwrap()
    }

    /// Commits the working tree under the annotated tag `tag`, whose object is not the commit, and answers the commit.
    fn commit(&self, tag: &str) -> String {
        let repository = self.release.tree.workspace_dir();
        let spec = CommitSpec {
            message: tag.to_owned(),
            ..CommitSpec::default()
        };
        let commit = self.git().commit(&repository, &spec).unwrap();
        self.git()
            .run(&repository, &["tag", "--annotate", "-m", tag, tag])
            .unwrap();
        commit
    }

    /// Writes `version` to the manifest and the lockfile, and changes nothing else.
    fn version(&self, version: &str) {
        let source = self.release.path("crates/core/src/lib.rs");
        let text = std::fs::read_to_string(&source).unwrap();
        self.release
            .manifests(version, &format!("https://github.com/{OFFICIAL}"));
        std::fs::write(source, text).unwrap();
        self.release.write("Cargo.lock", &lockfile(version));
    }

    fn runs(&self, tag: &str, runs: &[String]) {
        self.release.answers(&runs_path(OFFICIAL, tag), runs);
    }

    /// Replaces `from` in `file` of the working tree.
    fn edit(&self, file: &str, from: &str, to: &str) {
        let text = std::fs::read_to_string(self.release.path(file)).unwrap();
        assert!(text.contains(from), "{file} lacks {from}");
        self.release.write(file, &text.replacen(from, to, 1));
    }

    /// Tags the working tree as the stable release, which then passes both boundaries on the evidence of `candidate`.
    fn passes(&self, candidate: &str) {
        self.commit(STABLE);
        self.release.passes_asking(&[format!(
            "api --hostname github.com --paginate --jq .workflow_runs[] | {{id, repository: .repository.full_name, \
             event, head_branch, head_sha, status, conclusion}} {}",
            runs_path(OFFICIAL, candidate)
        )]);
    }

    /// Tags the working tree as the stable release, whose only failure at both boundaries is then its promotion, for
    /// the reasons `details`.
    fn fails(&self, details: &[&str]) {
        self.commit(STABLE);
        let expected: Vec<_> = details
            .iter()
            .map(|detail| ("promotion", *detail))
            .collect();
        self.release.fails(&expected);
    }
}

/// A lockfile of the two members at `version`, and of a registry package at the candidate's version.
fn lockfile(version: &str) -> String {
    format!(
        "version = 4\n\n\
         [[package]]\nname = \"other\"\nversion = \"0.1.0-rc.1\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"00\"\n\n\
         [[package]]\nname = \"winter-workspace\"\nversion = \"{version}\"\ndependencies = [\n \"other\",\n]\n\n\
         [[package]]\nname = \"winter-workspace-core\"\nversion = \"{version}\"\n"
    )
}

/// The record of a completed official run for a push of `tag` at `commit`.
fn run(tag: &str, commit: &str, conclusion: &str) -> String {
    format!(
        r#"{{"conclusion":"{conclusion}","event":"push","head_branch":"{tag}","head_sha":"{commit}","id":7,"repository":"{OFFICIAL}","status":"completed"}}"#
    )
}

#[test]
fn a_version_only_promotion_of_the_highest_verified_candidate_passes() {
    Promotion::of(1).passes(CANDIDATE);
    // Ten is higher than nine, though its tag sorts before it.
    Promotion::of(10).passes("v0.1.0-rc.10");

    // Failures of lower candidates do not matter, nor do candidates of other versions.
    let promotion = Promotion::of(2);
    let (first, commit) = &promotion.candidates[0];
    promotion.runs(first, &[run(first, commit, "failure")]);
    let repository = promotion.release.tree.workspace_dir();
    for tag in ["v0.1.1-rc.3", "v0.2.0-rc.3", "v1.1.0-rc.3", "v0.1.0-beta.3"] {
        promotion.git().run(&repository, &["tag", tag]).unwrap();
    }
    promotion.passes("v0.1.0-rc.2");
}

#[test]
fn an_older_success_does_not_cover_a_newer_failure() {
    // The source is that of the first candidate, which succeeded, or of the second, which did not.
    for source in ["// 1\n", "// 2\n"] {
        let promotion = Promotion::of(2);
        let (tag, commit) = &promotion.candidates[1];
        promotion.runs(tag, &[run(tag, commit, "failure")]);
        promotion.release.write("crates/core/src/lib.rs", source);
        let failed = "for v0.1.0-rc.2 has conclusion \"failure\", not success";
        if source == "// 1\n" {
            promotion.fails(&[failed, "crates/core/src/lib.rs changed between v0.1.0-rc.2"]);
        } else {
            promotion.fails(&[failed]);
        }
    }

    // A candidate that failed before its release, and one whose tag is gone.
    let unreleased = Promotion::of(2);
    let (tag, commit) = &unreleased.candidates[1];
    unreleased.runs(tag, &[run(tag, commit, "failure")]);
    unreleased.release.releases(&[(CANDIDATE, false, true)]);
    unreleased.fails(&[
        "has no release of v0.1.0-rc.2",
        "has conclusion \"failure\"",
    ]);

    let untagged = Promotion::of(2);
    let repository = untagged.release.tree.workspace_dir();
    untagged
        .git()
        .run(&repository, &["tag", "--delete", "v0.1.0-rc.2"])
        .unwrap();
    untagged.fails(&["refs/tags/v0.1.0-rc.2"]);

    // Two runs of one candidate.
    let promotion = Promotion::of(1);
    let (tag, commit) = &promotion.candidates[0];
    for conclusions in [["success", "failure"], ["failure", "success"]] {
        promotion.runs(tag, &conclusions.map(|c| run(tag, commit, c)));
        if conclusions[0] == "success" {
            promotion.fails(&["has conclusion \"failure\""]);
        } else {
            promotion
                .release
                .fails(&[("promotion", "has conclusion \"failure\"")]);
        }
    }
}

#[test]
fn a_stable_tag_without_a_published_candidate_is_rejected() {
    let promotion = Promotion::of(0);
    promotion.fails(&["has no candidate v0.1.0-rc.N"]);

    for (draft, prerelease) in [(true, true), (false, false)] {
        let promotion = Promotion::of(1);
        promotion
            .release
            .releases(&[(CANDIDATE, draft, prerelease)]);
        promotion.fails(&["v0.1.0-rc.1 is not a published prerelease"]);
    }
    let promotion = Promotion::of(1);
    promotion.release.answers(
        &releases_path(OFFICIAL),
        &[format!("{{\"tag_name\":\"{CANDIDATE}\"}}")],
    );
    promotion.fails(&["v0.1.0-rc.1 is not a published prerelease"]);
}

#[test]
fn missing_or_mismatched_run_evidence_is_rejected() {
    for (from, to, detail) in [
        (OFFICIAL, "example/workspace-fork", "has repository"),
        ("\"push\"", "\"workflow_dispatch\"", "has event"),
        (CANDIDATE, "v0.1.0-rc.2", "has head_branch"),
        ("\"completed\"", "\"in_progress\"", "has status"),
        ("\"success\"", "null", "has conclusion null"),
        ("\"success\"", "\"cancelled\"", "has conclusion"),
        ("\"success\"", "\"skipped\"", "has conclusion"),
        ("\"head_sha\":\"", "\"head_sha\":\"0", "has head_sha"),
        ("{", "[", "cannot tell whether release.yml verified"),
    ] {
        let promotion = Promotion::of(1);
        let (tag, commit) = &promotion.candidates[0];
        let record = run(tag, commit, "success");
        assert!(record.contains(from), "{from}");
        promotion.runs(tag, &[record.replacen(from, to, 1)]);
        promotion.fails(&[detail]);
    }

    // A fork verified the same tag at the same commit, and the official repository did not.
    let promotion = Promotion::of(1);
    let (tag, commit) = &promotion.candidates[0];
    let fork = FORK.to_lowercase();
    promotion.runs(tag, &[]);
    promotion.release.answers(
        &runs_path(&fork, tag),
        &[run(tag, commit, "success").replace(OFFICIAL, &fork)],
    );
    promotion.fails(&["has no release.yml run for v0.1.0-rc.1"]);

    // The run lookup alone fails, and then every lookup does.
    let promotion = Promotion::of(1);
    promotion
        .release
        .remove(&format!("../github/{}", runs_path(OFFICIAL, CANDIDATE)));
    promotion.fails(&["cannot tell whether release.yml verified v0.1.0-rc.1: gh: "]);
    promotion.release.write("../github/failure", "HTTP 502");
    promotion.release.fails(&[
        ("promotion", "cannot tell the candidates"),
        ("not-published", "cannot tell whether"),
    ]);
}

#[test]
fn a_promotion_that_changes_more_than_the_version_is_rejected() {
    let lock = "Cargo.lock of v0.1.0 is not that of v0.1.0-rc.1";
    let manifest = "Cargo.toml of v0.1.0 is not that of v0.1.0-rc.1";
    for (file, from, to, detail) in [
        ("Cargo.lock", "checksum = \"00\"", "checksum = \"01\"", lock),
        ("Cargo.lock", "0.1.0-rc.1", "0.1.0", lock),
        ("Cargo.lock", " \"other\",\n", "", lock),
        ("Cargo.lock", "version = 4", "version = 3", lock),
        (
            "Cargo.toml",
            "[workspace.package]",
            "# A comment.\n[workspace.package]",
            manifest,
        ),
        ("CHANGELOG.md", "First.", "Second.", "CHANGELOG.md changed"),
        (
            "crates/cli/src/lib.rs",
            "",
            "// More.\n",
            "crates/cli/src/lib.rs changed",
        ),
        (
            "dist-workspace.toml",
            "[dist]",
            "[dist]\nci = \"github\"",
            "dist-workspace.toml changed",
        ),
    ] {
        let promotion = Promotion::of(1);
        promotion.edit(file, from, to);
        promotion.fails(&[detail]);
    }

    let stale = Promotion::of(1);
    stale.release.write("Cargo.lock", &lockfile("0.1.0-rc.1"));
    stale.fails(&[lock]);

    let added = Promotion::of(1);
    added.release.write("docs/new file.md", "New.\n");
    added.fails(&["docs/new file.md changed"]);
    let removed = Promotion::of(1);
    removed.release.remove("crates/core/src/lib.rs");
    removed.release.write("crates/core/src/main.rs", "// 1\n");
    removed.fails(&[
        "crates/core/src/lib.rs changed",
        "crates/core/src/main.rs changed",
    ]);

    for file in ["CHANGELOG.md", "Cargo.toml", "Cargo.lock"] {
        let promotion = Promotion::of(1);
        set_mode(&promotion.release.path(file), 0o755);
        promotion.fails(&[&format!("{file} changed")]);
    }
}

#[test]
fn a_stable_tag_that_is_not_the_checkout_is_rejected() {
    let promotion = Promotion::of(1);
    promotion.commit(STABLE);
    let repository = promotion.release.tree.workspace_dir();
    promotion
        .git()
        .run(
            &repository,
            &["commit", "--quiet", "--allow-empty", "-m", "Next"],
        )
        .unwrap();
    promotion
        .release
        .fails(&[("promotion", "the checkout is at")]);
}

#[test]
fn unknown_repository_flags_are_rejected() {
    for repository in [OFFICIAL, FORK] {
        for (flags, detail) in [
            ("\"private\": false", "repository.fork is missing"),
            (
                "\"fork\": null, \"private\": false",
                "repository.fork is null",
            ),
            (
                "\"fork\": \"false\", \"private\": false",
                "repository.fork is \"false\"",
            ),
            (
                "\"fork\": \"true\", \"private\": false",
                "repository.fork is \"true\"",
            ),
            ("\"fork\": 0, \"private\": false", "repository.fork is 0"),
            ("\"fork\": true", "repository.private is missing"),
            (
                "\"fork\": false, \"private\": \"false\"",
                "repository.private is \"false\"",
            ),
        ] {
            let release = Release::new(repository, true, CANDIDATE);
            release.flags(flags);
            release.rejects_the_repository(detail);
        }
    }
}

#[test]
fn a_repository_url_other_than_the_events_is_rejected() {
    for url in [
        "https://github.com/c5xlabs/winter-workspace",
        "https://github.com/example/workspace-fork.git",
        "http://github.com/example/workspace-fork",
    ] {
        let release = Release::new(FORK, true, CANDIDATE);
        release.manifests("0.1.0-rc.1", url);
        release.rejects_the_repository(&format!("names `{url}`"));
    }
}

#[test]
fn an_event_that_is_not_this_tags_push_is_rejected() {
    let event = "../tmp/event.json";
    for (from, to, detail) in [
        ("refs/tags/", "refs/heads/", "the event pushed"),
        ("rc.1\"", "rc.2\"", "the event pushed"),
        (FORK, OFFICIAL, "the event describes"),
        ("{", "", "as JSON"),
    ] {
        let release = Release::new(FORK, true, CANDIDATE);
        let text = std::fs::read_to_string(release.path(event)).unwrap();
        release.write(event, &text.replacen(from, to, 1));
        release.rejects_the_repository(detail);
    }
    for (event_name, detail) in [
        ("workflow_dispatch", "expected a push event"),
        ("", "GITHUB_EVENT_NAME is not set"),
    ] {
        let mut release = Release::new(FORK, true, CANDIDATE);
        release.event_name = event_name;
        release.rejects_the_repository(detail);
    }
    let release = Release::new(FORK, true, CANDIDATE);
    release.remove(event);
    release.rejects_the_repository("cannot read the push event");
}

#[test]
fn a_malformed_tag_or_a_mismatched_version_is_named() {
    for tag in ["v0.1", "0.1.0-rc.1", "v0.1.0-rc.0", "v0.1.0-beta.1"] {
        let mut release = Release::new(OFFICIAL, false, CANDIDATE);
        release.tag = tag.to_owned();
        assert!(!release.fails(&[("tag-format", tag)]));
    }

    let release = Release::new(OFFICIAL, false, CANDIDATE);
    release.manifests("0.1.0-rc.2", "https://github.com/c5xlabs/winter-workspace");
    release.fails(&[
        (
            "version-agrees",
            "[workspace.package] version is `0.1.0-rc.2`",
        ),
        ("version-agrees", "package winter-workspace is 0.1.0-rc.2"),
        (
            "version-agrees",
            "package winter-workspace-core is 0.1.0-rc.2",
        ),
    ]);

    let release = Release::new(OFFICIAL, false, CANDIDATE);
    release.write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"winter-workspace-core\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    release.fails(&[("version-agrees", "package winter-workspace-core is 0.1.0")]);
}

#[test]
fn pending_or_missing_notes_are_named() {
    let pending = Release::new(OFFICIAL, false, CANDIDATE);
    pending.write(
        "changes/unreleased/new-flag.md",
        "---\nkind: added\n---\nNew.\n",
    );
    pending.fails(&[("notes-present", "changes/unreleased/new-flag.md")]);

    for (changelog, detail) in [
        ("# Changelog\n", "no `## 0.1.0` section"),
        ("## 0.1.0-rc.1\n\nFirst.\n", "no `## 0.1.0` section"),
        ("## 0.1.0\n\n## 0.0.9\n\nOld.\n", "empty `## 0.1.0` section"),
    ] {
        let release = Release::new(OFFICIAL, false, CANDIDATE);
        release.write("CHANGELOG.md", changelog);
        release.fails(&[("notes-present", detail)]);
    }
    let release = Release::new(OFFICIAL, false, CANDIDATE);
    release.remove("CHANGELOG.md");
    release.fails(&[("notes-present", "cannot read the changelog")]);
}

#[test]
fn an_existing_release_or_an_inconclusive_lookup_is_named() {
    let released = Release::new(FORK, true, CANDIDATE);
    released.releases(&[("v0.0.9", false, false), (CANDIDATE, false, true)]);
    released.fails(&[("not-published", "already has a release of v0.1.0-rc.1")]);

    // Including the answer GitHub gives for a repository the token cannot read.
    for failure in [
        "HTTP 502",
        "gh: Not Found (HTTP 404)",
        "release not found",
        "",
    ] {
        let release = Release::new(FORK, true, CANDIDATE);
        release.write("../github/failure", failure);
        release.fails(&[("not-published", "cannot tell whether")]);
    }
    for answer in ["<html>", "{\"draft\":false}"] {
        let release = Release::new(FORK, true, CANDIDATE);
        release.answers(&releases_path(FORK), &[answer.to_owned()]);
        release.fails(&[("not-published", "cannot tell whether")]);
    }
}

#[test]
fn an_incomplete_workflow_or_a_live_tap_is_named() {
    for (list, job) in [
        ("plan-jobs", "./release-check-plan"),
        ("publish-jobs", "./release-check"),
        ("publish-jobs", "./release-smoke"),
        ("publish-jobs", "./release-formula"),
        ("post-announce-jobs", "./release-verify"),
        ("post-announce-jobs", "./release-body"),
    ] {
        let release = Release::new(OFFICIAL, false, CANDIDATE);
        release.write(
            "dist-workspace.toml",
            &JOBS.replace(&format!("\"{job}\""), "\"./other\""),
        );
        release.fails(&[("required-jobs", &format!("{list} lacks {job}"))]);
    }
    for (config, detail) in [
        (
            JOBS.replace("-formula\"]", "-formula\", 'homebrew']"),
            "the live tap",
        ),
        ("[dist".to_owned(), "cannot read dist-workspace.toml"),
    ] {
        let release = Release::new(OFFICIAL, false, CANDIDATE);
        release.write("dist-workspace.toml", &config);
        release.fails(&[("required-jobs", detail)]);
    }
    let release = Release::new(OFFICIAL, false, CANDIDATE);
    release.remove("dist-workspace.toml");
    release.fails(&[("required-jobs", "dist-workspace.toml is missing")]);
}

#[test]
fn both_workflows_are_the_same_read_only_job_on_the_callers_tag() {
    // The plan job also leaves the marker that `release_workflow.rs` judges; every other line is the same.
    let marker = |text: &str| {
        format!(
            "      - run: echo '{text}' > {PLAN_MARKER}\n      - uses: \
             actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2\n        with:\n          \
             name: artifacts-release-check-plan\n          path: {PLAN_MARKER}\n          overwrite: true\n"
        )
    };
    let job = |name: &str| {
        let text = workflow(name);
        let (_, job) = text.split_once("\npermissions:\n").expect("permissions");
        let mut job = job.replace(&format!("\n  {name}:\n"), "\n  JOB:\n");
        if name == "release-check-plan" {
            for text in [PLAN_BLOCKED, PLAN_CLEARED] {
                assert_eq!(job.matches(&marker(text)).count(), 1, "{text}");
                job = job.replace(&marker(text), "");
            }
        }
        job
    };
    for name in BOUNDARIES {
        assert_eq!(
            job(name),
            r#"  contents: read
  actions: read

jobs:
  JOB:
    runs-on: ubuntu-24.04
    timeout-minutes: 15
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          fetch-depth: 0                      # the promotion check compares candidate tags
          persist-credentials: false
      - run: rustup toolchain install          # reads rust-toolchain.toml
      - run: cargo fetch --locked
      - run: cargo dev release check "$TAG"
        env:
          TAG: ${{ github.ref_name }}
          GH_TOKEN: ${{ github.token }}
"#,
            "{name}"
        );
        let text = workflow(name);
        assert!(text.contains("\non:\n  workflow_call:\n"), "{name}");
        for trigger in ["push:", "pull_request", "workflow_dispatch", "secrets"] {
            assert!(!text.contains(trigger), "{name} holds {trigger}");
        }
    }
}
