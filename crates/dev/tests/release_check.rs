//! `cargo dev release check`, run as each release workflow runs it, on a scratch checkout with a fixture push event
//! and a stand-in `gh`. Only the toolchain's own `cargo` is real, reading the scratch manifests offline.

use std::path::{Path, PathBuf};

use winter_workspace_test_support::{Exit, TempTree, invoke};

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
        release.write("../bin/releases", "v0.0.9\nv0.1.0-rc.10\n");
        let root = release.tree.root().display();
        release
            .tree
            .executable(
                &release.tree.root().join("bin/gh"),
                &format!(
                    "#!/bin/sh\necho \"$*\" >> '{root}/calls/gh'\n\
                     cat '{root}/bin/releases'\n\
                     [ ! -f '{root}/bin/failure' ] || {{ cat '{root}/bin/failure' >&2; exit 1; }}\n"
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
        for boundary in BOUNDARIES {
            let (report, calls) = self.run(boundary);
            assert_eq!(report, Vec::<String>::new(), "{boundary}");
            assert_eq!(
                calls,
                format!(
                    "api --hostname github.com --paginate --jq .[].tag_name repos/{}/releases?per_page=100\n",
                    self.repository.to_lowercase()
                ),
                "only the event repository is asked"
            );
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
fn a_stable_tag_passes_nowhere() {
    let closed = ("promotion", "stable publication is closed");
    Release::new(OFFICIAL, false, STABLE).fails(&[closed]);
    for (repository, detail) in [(OFFICIAL, "is a fork"), (FORK, "candidates only")] {
        let release = Release::new(repository, true, STABLE);
        assert!(!release.fails(&[("repository", detail), closed]));
    }
    let unknown = Release::new(OFFICIAL, false, STABLE);
    unknown.flags("\"private\": false");
    unknown.fails(&[("repository", "repository.fork is missing"), closed]);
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
    released.write("../bin/releases", "v0.0.9\nv0.1.0-rc.1\n");
    released.fails(&[("not-published", "already has a release of v0.1.0-rc.1")]);

    // Including the answer GitHub gives for a repository the token cannot read.
    for failure in [
        "HTTP 502",
        "gh: Not Found (HTTP 404)",
        "release not found",
        "",
    ] {
        let release = Release::new(FORK, true, CANDIDATE);
        release.write("../bin/failure", failure);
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
    let job = |name: &str| {
        let text = workflow(name);
        let (_, job) = text.split_once("\npermissions:\n").expect("permissions");
        job.replace(&format!("\n  {name}:\n"), "\n  JOB:\n")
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
