//! `cargo dev release body`, run as the release workflow runs it, on a scratch checkout with a fixture push event and a
//! stand-in `gh` that serves one release. The instructions it writes are then run, as rendered, against a stand-in
//! `winter` launcher of either generation. Only the toolchain's own `cargo` is real.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use winter_workspace_test_support::{Exit, Observation, TempTree, invoke};

const OFFICIAL: &str = "c5xlabs/winter-workspace";
const FORK: &str = "Example/Workspace.Fork";
const FORK_LOWER: &str = "example/workspace.fork";
const CANDIDATE: &str = "0.1.0-rc.1";

/// A page as cargo-dist writes it: the notes, the hint, the downloads and the attestations. The notes quote the hint.
const PUBLISHED: &str = r#"## Release Notes

### Added

- First release.

```md
### Install prebuilt binaries via Homebrew
```

## Install winter-workspace VERSION

### Install prebuilt binaries via Homebrew

```sh
brew install c5xlabs/tap/winter-workspace
```

## Download winter-workspace VERSION

|  File  | Platform | Checksum |
|--------|----------|----------|
| [winter-workspace-aarch64-apple-darwin.tar.xz](https://github.com/OWNER/releases/download/vVERSION/a.tar.xz) | Apple Silicon macOS | [checksum](https://github.com/OWNER/a.tar.xz.sha256) |

## Verifying GitHub Artifact Attestations

```sh
gh attestation verify <file-path of downloaded artifact> --repo OWNER
```

"#;

const HINT: &str = "### Install prebuilt binaries via Homebrew\n\n```sh\nbrew install c5xlabs/tap/winter-workspace\n```\n";

const REHEARSAL: &str = r#"### Rehearsal from example/workspace.fork

This candidate was published by a fork. Run these steps in one shell. Only the install reads from the fork, and it
keeps the release in a cache home of its own.

1. Install it. This prints the launcher's report, which must name `example/workspace.fork`. Stop if it ends in an error.

   ```sh
   reported_home=
   report=$(WINTER_WORKSPACE_RELEASE_REPO=example/workspace.fork winter install workspace 0.1.0-rc.1 2>&1) &&
     reported_home=$(printf '%s\n' "$report" | sed -n 's|^winter: workspace rehearsal from example/workspace\.fork; XDG_CACHE_HOME=||p')
   printf '%s\n' "$report"
   : "${reported_home:?not installed from example/workspace.fork}"
   ```

2. Run it from the reported home, offline. It must print `winter-workspace 0.1.0-rc.1`. An error, such as a release
   missing from that home, fails the rehearsal.

   If `winter --help` lists `--offline`:

   ```sh
   XDG_CACHE_HOME="${reported_home:?}" winter --offline run workspace 0.1.0-rc.1 -- --version
   ```

   With an earlier launcher, which always runs offline, select the version in a disposable project:

   ```sh
   (
     project=$(mktemp -d) && cd "$project" || exit 1
     trap 'cd / && rm -rf "$project"' EXIT
     printf '[versions]\nworkspace = "0.1.0-rc.1"\n' >.winterrc
     export WINTER_OFFLINE=1
     XDG_CACHE_HOME="${reported_home:?}" winter workspace --version
   )
   ```
"#;

fn workflow() -> String {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/release-body.yml");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A published release, in a tree that also holds the checkout it was tagged from.
struct Release {
    tree: TempTree,
    tag: String,
    repository: String,
}

impl Release {
    fn new(repository: &str, fork: bool, version: &str) -> Self {
        let release = Release {
            tree: TempTree::new().expect("a tree"),
            tag: format!("v{version}"),
            repository: repository.to_owned(),
        };
        release.write(
            "workspace/Cargo.toml",
            &format!(
                "[package]\nname = \"winter-workspace\"\nedition = \"2024\"\nversion = \"{version}\"\n\
                 repository = \"https://github.com/{repository}\"\n"
            ),
        );
        release.write("workspace/src/lib.rs", "");
        release.write("workspace/crates/cli/.keep", "");
        release.write(
            "tmp/event.json",
            &json!({
                "ref": format!("refs/tags/v{version}"),
                "repository": {"full_name": repository, "fork": fork, "private": false},
            })
            .to_string(),
        );
        release.serve(&release.published());
        let root = release.tree.root().display();
        release.executable(
            "bin/gh",
            &format!(
                r#"#!/bin/sh
echo "$*" >> '{root}/calls/gh'
case "$*" in
*' PATCH '*) operation=write ;;
*) operation=read ;;
esac
if [ -f "{root}/bin/$operation-fails" ]; then echo 'HTTP 502' >&2; exit 1; fi
case $operation in
write) cat > '{root}/calls/request' ;;
read) cat '{root}/bin/release.json' ;;
esac
"#
            ),
        );
        release
    }

    fn path(&self, file: &str) -> PathBuf {
        self.tree.root().join(file)
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.path(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn executable(&self, file: &str, text: &str) {
        self.tree.executable(&self.path(file), text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.path(file)).unwrap_or_default()
    }

    /// The page cargo-dist wrote for this release.
    fn published(&self) -> String {
        PUBLISHED
            .replace("VERSION", self.tag.trim_start_matches('v'))
            .replace("OWNER", &self.repository)
    }

    /// Makes `body` the page GitHub holds.
    fn serve(&self, body: &str) {
        let release = json!({"id": 4711, "tag_name": self.tag, "body": body});
        self.write("bin/release.json", &release.to_string());
    }

    /// Runs the workflow's driver command. Answers its report and the calls `gh` got.
    fn run(&self) -> (String, Vec<String>) {
        for file in ["calls/gh", "calls/request"] {
            let _ = std::fs::remove_file(self.path(file));
        }
        let text = workflow();
        let commands: Vec<_> = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("- run: cargo dev "))
            .collect();
        assert_eq!(commands, ["release body \"$TAG\""]);
        let mut invocation = self
            .tree
            .invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace-dev")));
        invocation.args = vec!["release".into(), "body".into(), self.tag.clone().into()];
        let cargo = std::env::var("CARGO").expect("cargo sets CARGO for the tests it runs");
        for (key, value) in [
            ("CARGO", cargo.as_str()),
            (
                "CARGO_MANIFEST_DIR",
                self.path("workspace/crates/cli").to_str().unwrap(),
            ),
            ("GITHUB_EVENT_NAME", "push"),
            (
                "GITHUB_EVENT_PATH",
                self.path("tmp/event.json").to_str().unwrap(),
            ),
            ("GITHUB_REPOSITORY", &self.repository),
        ] {
            invocation.env.set(key, value);
        }
        let observed = invoke(invocation).expect("the command runs");
        let report = String::from_utf8(observed.stderr).unwrap();
        assert!(observed.stdout.is_empty());
        let code = i32::from(!report.is_empty());
        assert_eq!(observed.exit, Exit::Code(code), "{report}");
        let calls = self.read("calls/gh").lines().map(str::to_owned).collect();
        (report, calls)
    }

    fn read_call(&self) -> String {
        format!(
            "api --hostname github.com repos/{}/releases/tags/{}",
            self.repository.to_lowercase(),
            self.tag
        )
    }

    /// Edits the page once and answers the body written. A second run must read it back and write nothing.
    fn edit(&self) -> String {
        let (report, calls) = self.run();
        assert_eq!(report, "");
        let write = format!(
            "api --hostname github.com --method PATCH repos/{}/releases/4711 --input -",
            self.repository.to_lowercase()
        );
        assert_eq!(calls, [self.read_call(), write]);
        let request: Value = serde_json::from_str(&self.read("calls/request")).unwrap();
        assert_eq!(
            request.as_object().unwrap().len(),
            1,
            "only the body is edited"
        );
        let body = request["body"].as_str().unwrap().to_owned();
        for served in [body.clone(), body.replace('\n', "\r\n")] {
            self.serve(&served);
            assert_eq!(self.run(), (String::new(), vec![self.read_call()]));
        }
        body
    }

    /// Fails at `step` naming `detail`, without writing. Answers the calls `gh` got.
    fn fails(&self, step: &str, detail: &str) -> Vec<String> {
        let (report, calls) = self.run();
        assert_eq!(report.lines().count(), 1, "{report}");
        assert!(
            report.starts_with(&format!("release-body: {step}: ")) && report.contains(detail),
            "expected {step}: {detail}, saw {report}"
        );
        assert_eq!(self.read("calls/request"), "");
        calls
    }
}

#[test]
fn an_official_page_shows_the_plain_install_command() {
    for version in [CANDIDATE, "0.1.0"] {
        let release = Release::new(OFFICIAL, false, version);
        let instructions =
            format!("### Install with winter\n\n```sh\nwinter install workspace {version}\n```\n");
        let before = release.published();

        let after = release.edit();

        assert_eq!(after, before.replace(HINT, &instructions));
        assert_ne!(after, before);
        assert!(!after.contains("WINTER_WORKSPACE_RELEASE_REPO"));
    }
}

#[test]
fn a_rehearsal_page_names_the_fork_and_the_candidate() {
    let release = Release::new(FORK, true, CANDIDATE);
    let before = release.published();

    let after = release.edit();

    assert_eq!(after, before.replace(HINT, REHEARSAL));
    assert_eq!(after.matches("WINTER_WORKSPACE_RELEASE_REPO").count(), 1);
}

#[test]
fn a_failed_read_or_write_is_reported() {
    let release = Release::new(FORK, true, CANDIDATE);
    release.write("bin/write-fails", "");
    assert_eq!(release.fails("write", "HTTP 502").len(), 2);
    release.write("bin/read-fails", "");
    assert_eq!(release.fails("read", "HTTP 502"), [release.read_call()]);

    let release = Release::new(FORK, true, CANDIDATE);
    for (answer, detail) in [
        ("<html>".to_owned(), "as JSON"),
        (
            json!({"id": 1, "tag_name": "v9.9.9", "body": "x"}).to_string(),
            "v9.9.9",
        ),
        (
            json!({"id": 1, "tag_name": release.tag, "body": null}).to_string(),
            "no body",
        ),
    ] {
        release.write("bin/release.json", &answer);
        assert_eq!(release.fails("read", detail), [release.read_call()]);
    }
}

#[test]
fn a_page_with_neither_the_hint_nor_the_instructions_is_reported() {
    let release = Release::new(OFFICIAL, false, CANDIDATE);
    for body in [
        String::new(),
        release.published().replace(HINT, ""),
        release.published().replace(
            HINT,
            "### Install with winter\n\n```sh\nwinter install workspace 0.0.9\n```\n",
        ),
    ] {
        release.serve(&body);
        let calls = release.fails("instructions", "has neither");
        assert_eq!(calls, [release.read_call()]);
    }
}

#[test]
fn a_tag_that_may_not_be_released_there_asks_github_nothing() {
    for (repository, fork, version, step, detail) in [
        (
            "paul-gross/winter",
            false,
            CANDIDATE,
            "repository",
            "never publishes",
        ),
        (OFFICIAL, true, CANDIDATE, "repository", "is a fork"),
        (FORK, false, CANDIDATE, "repository", "nor a fork"),
        (FORK, true, "0.1.0", "repository", "candidates only"),
        (
            OFFICIAL,
            false,
            "0.1.0-beta.1",
            "tag-format",
            "v0.1.0-beta.1",
        ),
    ] {
        let release = Release::new(repository, fork, version);
        assert_eq!(release.fails(step, detail), Vec::<String>::new());
    }
}

#[test]
fn the_workflow_writes_contents_alone_and_holds_no_secret() {
    let text = workflow();
    let (head, job) = text.split_once("\npermissions:\n").expect("permissions");
    assert!(head.ends_with(
        "\non:\n  workflow_call:\n    inputs:\n      plan:\n        required: true\n        type: string\n"
    ));
    assert_eq!(
        job,
        r#"  contents: write

jobs:
  release-body:
    runs-on: ubuntu-24.04
    timeout-minutes: 15
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          persist-credentials: false
      - run: rustup toolchain install          # reads rust-toolchain.toml
      - run: cargo fetch --locked
      - run: cargo dev release body "$TAG"
        env:
          TAG: ${{ github.ref_name }}
          GH_TOKEN: ${{ github.token }}
"#
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Generation {
    /// Takes `--offline` and `run`, and fetches a missing version from upstream unless offline.
    Managed,
    /// Dispatches `winter workspace` from the cache and never fetches for it.
    Earlier,
}

/// The stand-in launcher. Upstream has the candidate too, so a run that may fetch succeeds with the wrong build.
/// It records its arguments, every fetch, and which build it launched.
fn launcher(root: &Path, generation: Generation, fault: &str) -> String {
    format!(
        r#"#!/bin/sh
echo "$* override=${{WINTER_WORKSPACE_RELEASE_REPO:-}}" >> '{root}/calls/winter'
generation={generation:?} fault={fault}
store() {{
    echo "$1" >> '{root}/calls/fetches'
    mkdir -p "$2/winter/versions/workspace" && echo "$1" > "$2/winter/versions/workspace/$3"
}}
launch() {{
    entry=$XDG_CACHE_HOME/winter/versions/workspace/$1
    if [ ! -f "$entry" ]; then
        if [ $generation = Earlier ] || [ -n "$offline" ]; then
            echo "winter: cannot run workspace: $1 is not cached" >&2; exit 1
        fi
        store upstream "$XDG_CACHE_HOME" "$1"
    fi
    cat "$entry" >> '{root}/calls/launched'
    echo "winter-workspace $1"
}}
offline=
if [ $generation = Managed ]; then
    [ "${{WINTER_OFFLINE:-}}" != 1 ] || offline=1
    if [ "$1" = --offline ]; then offline=1; shift; fi
fi
case "$generation $1" in
*' install')
    home=$XDG_CACHE_HOME repo=${{WINTER_WORKSPACE_RELEASE_REPO:-upstream}}
    if [ "$repo" != upstream ]; then
        home=$home/winter/rehearsals/$repo named=$repo
        [ $fault != other-repository ] || named=example/workspace-fork
        echo "winter: workspace rehearsal from $named; XDG_CACHE_HOME=$home" >&2
    fi
    if [ $fault = install-fails ]; then
        echo "workspace $3 failed"; echo "winter: cannot install workspace $3: HTTP 404" >&2; exit 1
    fi
    [ $fault = missing-entry ] || store "$repo" "$home" "$3"
    echo "workspace $3 fetched" ;;
'Managed run')
    [ "$2 $4 $5" = 'workspace -- --version' ] || exit 2
    launch "$3" ;;
*' workspace')
    [ "$2" = --version ] || exit 2
    version=$(sed -n 's/^workspace = "\(.*\)"$/\1/p' .winterrc) || exit 1
    launch "$version" ;;
*) exit 2 ;;
esac
"#,
        root = root.display(),
    )
}

/// The shell blocks of the install section of `body`, without the indentation of their list.
fn blocks(body: &str) -> Vec<String> {
    let (_, section) = body.split_once("\n## Install ").expect("the section");
    let (section, _) = section.split_once("\n## ").expect("a section after it");
    let mut blocks: Vec<String> = Vec::new();
    let mut indent = None;
    for line in section.lines() {
        match indent {
            None if line.trim_start() == "```sh" => {
                indent = line.find('`');
                blocks.push(String::new());
            }
            Some(_) if line.trim_start() == "```" => indent = None,
            Some(width) => {
                let block = blocks.last_mut().unwrap();
                block.push_str(line.get(width..).unwrap_or_default());
                block.push('\n');
            }
            None => {}
        }
    }
    blocks
}

/// The install block of a page, and the launch block each generation is sent to.
const INSTALL: usize = 0;
const fn launch(generation: Generation) -> usize {
    match generation {
        Generation::Managed => 1,
        Generation::Earlier => 2,
    }
}

/// A reader who runs blocks of a rendered page with a launcher of one generation.
struct Reader {
    release: Release,
    blocks: Vec<String>,
    cache: PathBuf,
}

impl Reader {
    /// The ordinary cache already holds upstream's build of the same version.
    fn new(repository: &str, fork: bool, generation: Generation, fault: &str) -> Self {
        let release = Release::new(repository, fork, CANDIDATE);
        let blocks = blocks(&release.edit());
        release.executable(
            "bin/winter",
            &launcher(release.tree.root(), generation, fault),
        );
        let invocation = release.tree.invocation(Path::new("/bin/sh"));
        let cache = invocation
            .env
            .variables()
            .find(|(key, _)| *key == "XDG_CACHE_HOME")
            .map(|(_, value)| PathBuf::from(value))
            .expect("a cache home");
        let entries = cache.join("winter/versions/workspace");
        std::fs::create_dir_all(&entries).unwrap();
        std::fs::write(entries.join(CANDIDATE), "upstream\n").unwrap();
        Reader {
            release,
            blocks,
            cache,
        }
    }

    /// Runs the numbered blocks, in order, in one shell.
    fn run(&self, numbers: &[usize]) -> Observation {
        let script: String = numbers.iter().map(|n| self.blocks[*n].as_str()).collect();
        let mut invocation = self.release.tree.invocation(Path::new("/bin/sh"));
        invocation.args = vec!["-c".into(), script.into()];
        invoke(invocation).expect("the shell runs")
    }

    /// The launcher's calls, each with the repository override it saw.
    fn calls(&self) -> Vec<String> {
        let calls = self.release.read("calls/winter");
        calls.lines().map(str::to_owned).collect()
    }

    fn rehearsal_home(&self) -> PathBuf {
        self.cache.join("winter/rehearsals").join(FORK_LOWER)
    }
}

#[test]
fn the_official_instructions_install_from_upstream() {
    let reader = Reader::new(OFFICIAL, false, Generation::Managed, "none");
    assert_eq!(reader.blocks.len(), 1);

    let observed = reader.run(&[INSTALL]);

    assert_eq!(observed.exit, Exit::Code(0));
    assert_eq!(reader.calls(), ["install workspace 0.1.0-rc.1 override="]);
    assert_eq!(reader.release.read("calls/fetches"), "upstream\n");
}

#[test]
fn the_rehearsal_instructions_run_the_forks_build_from_its_reported_home() {
    for (generation, command) in [
        (
            Generation::Managed,
            "--offline run workspace 0.1.0-rc.1 -- --version override=",
        ),
        (Generation::Earlier, "workspace --version override="),
    ] {
        let reader = Reader::new(FORK, true, generation, "none");
        assert_eq!(reader.blocks.len(), 3);

        let observed = reader.run(&[INSTALL, launch(generation)]);

        assert_eq!(observed.exit, Exit::Code(0), "{generation:?}");
        assert_eq!(
            String::from_utf8(observed.stdout).unwrap(),
            format!(
                "winter: workspace rehearsal from {FORK_LOWER}; XDG_CACHE_HOME={}\n\
                 workspace {CANDIDATE} fetched\nwinter-workspace {CANDIDATE}\n",
                reader.rehearsal_home().display()
            )
        );
        assert_eq!(
            reader.calls(),
            [
                format!("install workspace {CANDIDATE} override={FORK_LOWER}"),
                command.to_owned()
            ]
        );
        assert_eq!(
            reader.release.read("calls/fetches"),
            format!("{FORK_LOWER}\n")
        );
        assert_eq!(
            reader.release.read("calls/launched"),
            format!("{FORK_LOWER}\n")
        );
        let left: Vec<_> = std::fs::read_dir(reader.release.path("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["event.json"], "the disposable project is gone");
    }
}

#[test]
fn a_failed_or_misreported_install_stops_before_launch() {
    for generation in [Generation::Managed, Generation::Earlier] {
        for (fault, said) in [
            ("install-fails", "HTTP 404"),
            ("other-repository", "from example/workspace-fork"),
        ] {
            let reader = Reader::new(FORK, true, generation, fault);

            let observed = reader.run(&[INSTALL, launch(generation)]);

            assert!(!matches!(observed.exit, Exit::Code(0)), "{fault}");
            let stdout = String::from_utf8(observed.stdout).unwrap();
            assert!(
                stdout.contains(said),
                "the launcher's report is shown: {stdout}"
            );
            let stderr = String::from_utf8(observed.stderr).unwrap();
            assert!(stderr.contains("not installed from"), "{stderr}");
            assert_eq!(reader.calls().len(), 1, "{:?}", reader.calls());
        }

        // A terminal goes on to the next block, which refuses to launch without a reported home.
        let reader = Reader::new(FORK, true, generation, "none");
        let observed = reader.run(&[launch(generation)]);
        assert!(!matches!(observed.exit, Exit::Code(0)));
        assert_eq!(reader.calls(), Vec::<String>::new());
    }
}

#[test]
fn a_missing_rehearsal_entry_fails_without_an_official_fetch() {
    for (generation, block) in [
        (Generation::Managed, launch(Generation::Managed)),
        (Generation::Earlier, launch(Generation::Earlier)),
        // The earlier launcher's block, run by mistake on one that could fetch.
        (Generation::Managed, launch(Generation::Earlier)),
    ] {
        let reader = Reader::new(FORK, true, generation, "missing-entry");

        let observed = reader.run(&[INSTALL, block]);

        assert_eq!(observed.exit, Exit::Code(1), "{generation:?} {block}");
        let stderr = String::from_utf8(observed.stderr).unwrap();
        assert!(stderr.contains("is not cached"), "{stderr}");
        assert_eq!(reader.calls().len(), 2);
        assert_eq!(reader.release.read("calls/fetches"), "");
        assert_eq!(reader.release.read("calls/launched"), "");
    }
}
