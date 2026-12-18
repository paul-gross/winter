//! `scripts/release-formula.sh`, the formula check, run against a recording stand-in `brew` and staged archives of
//! the test's own, and the workflow that calls it. No test reaches the network or a real Homebrew.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use winter_workspace_test_support::{Exit, Observation, TempTree, invoke};

const OFFICIAL: &str = "c5xlabs/winter-workspace";
const FORK: &str = "Example/Workspace-Fork";
const TAG: &str = "v0.1.0-rc.1";
const VERSION: &str = "0.1.0-rc.1";

/// In the order the generated formula names them.
const TARGETS: [&str; 4] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-musl",
];

/// The target whose archive the stand-in `brew` installs.
const NATIVE: &str = TARGETS[3];

/// The calls that change Homebrew in a passing run, in order.
const LIFECYCLE: [&str; 5] = [
    "tap-new --no-git local/throwaway",
    "install local/throwaway/winter-workspace",
    "upgrade local/throwaway/winter-workspace",
    "uninstall --force local/throwaway/winter-workspace",
    "untap local/throwaway",
];

fn repository_file(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(file)
}

fn archive(target: &str) -> String {
    format!("winter-workspace-{target}.tar.xz")
}

fn sha256(file: &Path) -> String {
    format!("{:x}", Sha256::digest(std::fs::read(file).unwrap()))
}

/// The packaged stand-in, which records its arguments and working directory. `fault` breaks one answer.
fn packaged(calls: &Path, fault: &str) -> String {
    let version = match fault {
        "wrong-version" => "echo 'winter-workspace 0.1.0'".to_owned(),
        "version-fails" => "exit 1".to_owned(),
        _ => format!("echo 'winter-workspace {VERSION}'"),
    };
    let help = match fault {
        "wrong-help" => "echo 'Usage: something-else'",
        "help-fails" => "exit 1",
        _ => "echo 'Usage: winter-workspace [COMMAND]'; echo '  context  Read built-in guidance'",
    };
    format!(
        "#!/bin/sh\necho \"$* in $(pwd)\" >> '{}/exe'\ncase \"$*\" in\n--version) {version} ;;\n\
         --help) {help} ;;\n*) exit 2 ;;\nesac\n",
        calls.display()
    )
}

/// A `brew` whose prefix and taps are in the tree. Like the real one it checks an archive's digest before it
/// unpacks it, keeps the old version on an upgrade and will not remove a tap with a package installed. It picks the
/// native archive of a formula that names several. `bin/fault` holds the fault of the test.
fn brew(root: &Path) -> String {
    format!(
        r#"#!/bin/sh
t='{}'
fault=$(cat "$t/bin/fault")
echo "$*" >> "$t/calls/brew"
echo "$HOMEBREW_NO_AUTO_UPDATE|${{HOMEBREW_NO_INSTALL_FROM_API-unset}}|$HOMEBREW_CACHE|$XDG_CACHE_HOME" >> "$t/calls/env"
[ "$fault" = "fail $1" ] && {{ echo "Error: $1" >&2; exit 1; }}
prefix=$t/home/homebrew
tap=$prefix/Taps/local/homebrew-throwaway
formula=$tap/Formula/winter-workspace.rb
case "$1" in
--prefix) echo "$prefix" ;;
--repository) echo "$tap" ;;
tap-new) mkdir -p "$tap/Formula" ;;
install | upgrade)
    cp "$formula" "$t/calls/$1.rb"
    [ "$1" = install ] || [ -f "$prefix/Cellar/install" ] || exit 1
    archive=$(sed -n 's|^ *url "file://\(.*\)"$|\1|p' "$formula" | grep -e '{NATIVE}' -e '0\.0\.1')
    sum=$(sha256sum "$archive" | cut -c1-64)
    grep -q "sha256 \"$sum\"" "$formula" || {{ echo 'Error: SHA256 mismatch' >&2; exit 1; }}
    rm -rf "$prefix/stage"
    mkdir -p "$prefix/stage" "$prefix/bin" "$prefix/Cellar"
    tar -xJf "$archive" -C "$prefix/stage" || exit 1
    : > "$prefix/Cellar/$1"
    [ "$fault" = "no binary after $1" ] && {{ rm -f "$prefix/bin/winter-workspace"; exit 0; }}
    cp "$(find "$prefix/stage" -name winter-workspace -type f)" "$prefix/bin/winter-workspace"
    [ "$fault" = 'cache write' ] && : > "$XDG_CACHE_HOME/winter/versions/workspace/stray"
    exit 0 ;;
uninstall)
    rm -f "$prefix/Cellar/upgrade"
    [ "$2" = --force ] && rm -f "$prefix/Cellar/install"
    [ "$fault" = 'binary remains' ] || rm -f "$prefix/bin/winter-workspace"
    [ "$fault" = 'cache removed' ] && rm -rf "$XDG_CACHE_HOME/winter"
    exit 0 ;;
untap)
    [ -z "$(ls "$prefix/Cellar")" ] || {{ echo 'Error: Refusing to untap' >&2; exit 1; }}
    [ "$fault" = 'tap remains' ] || rm -rf "$tap" ;;
*) exit 2 ;;
esac
"#,
        root.display()
    )
}

/// The staged assets of a release of `TAG` at `repository`, and a runner's Homebrew.
struct Staged {
    tree: TempTree,
    repository: String,
}

impl Staged {
    fn new(repository: &str) -> Self {
        Self::packaging(repository, "")
    }

    /// `fault` is that of the packaged executable.
    fn packaging(repository: &str, fault: &str) -> Self {
        let staged = Staged {
            tree: TempTree::new().expect("a tree"),
            repository: repository.to_owned(),
        };
        let root = staged.tree.root();
        staged
            .tree
            .executable(&root.join("bin/brew"), &brew(root))
            .unwrap();
        staged.fault("");
        std::fs::create_dir_all(staged.asset("")).unwrap();
        for target in TARGETS {
            std::fs::write(staged.asset(&archive(target)), target).unwrap();
        }
        let package = format!("winter-workspace-{NATIVE}");
        staged
            .tree
            .executable(
                &root
                    .join("remotes/stage")
                    .join(&package)
                    .join("winter-workspace"),
                &packaged(&root.join("calls"), fault),
            )
            .unwrap();
        let mut pack = staged.tree.invocation(Path::new("/bin/sh"));
        pack.args = vec![
            "-c".into(),
            "tar -cJf \"$1\" -C \"$2\" \"$3\"".into(),
            "pack".into(),
            staged.asset(&archive(NATIVE)).into(),
            root.join("remotes/stage").into(),
            package.into(),
        ];
        assert_eq!(invoke(pack).expect("tar runs").exit, Exit::Code(0));
        staged.formula(&staged.generated(&format!("https://github.com/{repository}"), TAG));
        staged
    }

    fn asset(&self, name: &str) -> PathBuf {
        self.tree.root().join("remotes/staged").join(name)
    }

    fn formula(&self, text: &str) {
        std::fs::write(self.asset("winter-workspace.rb"), text).unwrap();
    }

    /// The fault of `brew`.
    fn fault(&self, fault: &str) {
        std::fs::write(self.tree.root().join("bin/fault"), fault).unwrap();
    }

    /// The formula cargo-dist generates, for a release of `tag` at `url`.
    fn generated(&self, url: &str, tag: &str) -> String {
        let download = |target: &str| {
            let name = archive(target);
            let sum = sha256(&self.asset(&name));
            format!("      url \"{url}/releases/download/{tag}/{name}\"\n      sha256 \"{sum}\"\n")
        };
        let [mac_arm, mac_intel, linux_arm, linux_intel] = TARGETS.map(download);
        let version = tag.trim_start_matches('v');
        format!(
            r##"class WinterWorkspace < Formula
  desc "The command-line tool that manages a Winter workspace."
  homepage "{url}"
  version "{version}"
  if OS.mac?
    if Hardware::CPU.arm?
{mac_arm}    end
    if Hardware::CPU.intel?
{mac_intel}    end
  end
  if OS.linux?
    if Hardware::CPU.arm?
{linux_arm}    end
    if Hardware::CPU.intel?
{linux_intel}    end
  end
  license "FSL-1.1-ALv2"

  BINARY_ALIASES = {{
    "aarch64-apple-darwin": {{}},
  }}

  def target_triple
    cpu = Hardware::CPU.arm? ? "aarch64" : "x86_64"
    "#{{cpu}}-unknown-linux-gnu"
  end

  def install
    bin.install "winter-workspace"
  end
end
"##
        )
    }

    /// The generated formula with `from` replaced by `to`.
    fn edited(&self, from: &str, to: &str) {
        let text = std::fs::read_to_string(self.asset("winter-workspace.rb")).unwrap();
        assert!(text.contains(from), "{from}");
        self.formula(&text.replacen(from, to, 1));
    }

    fn run(&self) -> Observation {
        self.run_as(TAG, &[("CI", "true"), ("GITHUB_ACTIONS", "true")])
    }

    fn run_as(&self, tag: &str, runner: &[(&str, &str)]) -> Observation {
        let mut invocation = self.tree.invocation(Path::new("/bin/sh"));
        invocation.args = vec![
            repository_file("scripts/release-formula.sh").into(),
            self.asset("").into(),
            tag.into(),
        ];
        invocation.env.set("GITHUB_REPOSITORY", &self.repository);
        invocation.env.set("HOMEBREW_NO_INSTALL_FROM_API", "1");
        for (name, value) in runner {
            invocation.env.set(name, value);
        }
        let observed = invoke(invocation).expect("the check runs");
        let left = std::fs::read_dir(self.tree.root().join("tmp")).unwrap();
        assert_eq!(left.count(), 0, "the scratch tree was left behind");
        observed
    }

    fn recorded(&self, name: &str) -> String {
        std::fs::read_to_string(self.tree.root().join("calls").join(name)).unwrap_or_default()
    }

    /// The calls of `brew` that change something.
    fn changes(&self) -> Vec<String> {
        self.recorded("brew")
            .lines()
            .filter(|call| !call.starts_with("--"))
            .map(str::to_owned)
            .collect()
    }

    /// `observed` failed at `step`, naming the release and `detail` on its last line.
    fn assert_fails(&self, observed: &Observation, tag: &str, step: &str, detail: &str) {
        let err = String::from_utf8_lossy(&observed.stderr);
        assert_eq!(observed.exit, Exit::Code(1), "{step}: {err}");
        assert!(observed.stdout.is_empty(), "{step}");
        let last = err.lines().last().unwrap_or_default();
        let start = format!("release-formula: {} {tag}: {step}: ", self.repository);
        assert!(
            last.starts_with(&start) && last.contains(detail),
            "expected {step}: {detail}, saw {err}"
        );
    }

    /// The formula is refused as generated, before Homebrew is asked anything.
    fn assert_formula_refused(&self, detail: &str) {
        self.assert_fails(&self.run(), TAG, "formula", detail);
        assert_eq!(self.recorded("brew"), "", "{detail}");
    }
}

#[test]
fn the_staged_formula_goes_through_the_whole_lifecycle() {
    for repository in [OFFICIAL, FORK] {
        let staged = Staged::new(repository);

        let observed = staged.run();

        let err = String::from_utf8_lossy(&observed.stderr);
        assert_eq!(observed.exit, Exit::Code(0), "{err}");
        assert_eq!(
            String::from_utf8_lossy(&observed.stdout),
            format!("release-formula: {repository} {TAG}: ok\n")
        );
        assert_eq!(staged.changes(), LIFECYCLE);

        // Homebrew saw homes of this run alone.
        let tmp = staged.tree.root().join("tmp");
        for line in staged.recorded("env").lines() {
            let fields: Vec<&str> = line.split('|').collect();
            let [update, api, downloads, cache] = fields[..] else {
                panic!("{line}");
            };
            assert_eq!((update, api), ("1", "unset"));
            assert!(Path::new(downloads).starts_with(&tmp), "{line}");
            assert!(Path::new(cache).starts_with(&tmp), "{line}");
            assert_ne!(downloads, cache);
        }

        // The fixture came first, then the generated formula with nothing but its URLs changed.
        assert!(
            staged
                .recorded("install.rb")
                .contains("  version \"0.0.1\"\n")
        );
        let generated = std::fs::read_to_string(staged.asset("winter-workspace.rb")).unwrap();
        let assets = format!("file://{}", staged.asset("").display());
        assert_eq!(
            staged.recorded("upgrade.rb"),
            generated.replace(
                &format!("https://github.com/{repository}/releases/download/{TAG}/"),
                &assets
            )
        );

        // The installed release ran, in an empty directory of the check.
        let ran = staged.recorded("exe");
        let ran: Vec<(&str, &str)> = ran
            .lines()
            .map(|line| line.split_once(" in ").unwrap())
            .collect();
        assert_eq!(
            ran.iter().map(|(args, _)| *args).collect::<Vec<_>>(),
            ["--help", "--version"]
        );
        assert!(ran.iter().all(|(_, cwd)| Path::new(cwd).starts_with(&tmp)));
    }
}

#[test]
fn a_developer_installation_is_refused() {
    for runner in [
        &[][..],
        &[("CI", "true")],
        &[("GITHUB_ACTIONS", "true")],
        &[("CI", "1"), ("GITHUB_ACTIONS", "true")],
    ] {
        let staged = Staged::new(OFFICIAL);
        let observed = staged.run_as(TAG, runner);
        staged.assert_fails(&observed, TAG, "refused", "not a GitHub Actions runner");
        assert_eq!(staged.recorded("brew"), "");
    }

    let staged = Staged::new(OFFICIAL);
    let installed = staged
        .tree
        .root()
        .join("home/homebrew/bin/winter-workspace");
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::write(&installed, "mine").unwrap();
    staged.assert_fails(&staged.run(), TAG, "refused", "is already installed");
    assert_eq!(staged.changes(), Vec::<String>::new());
    assert_eq!(std::fs::read_to_string(installed).unwrap(), "mine");
}

#[test]
fn a_wrong_tag_is_refused_before_homebrew() {
    let staged = Staged::new(OFFICIAL);
    for tag in ["", "0.1.0", "v0.1", "v0.1.0-rc.0", "v0.1.0-beta.1"] {
        let observed = staged.run_as(tag, &[("CI", "true"), ("GITHUB_ACTIONS", "true")]);
        staged.assert_fails(&observed, tag, "arguments", "the tag is not");
    }
    assert_eq!(staged.recorded("brew"), "");

    let url = format!("https://github.com/{OFFICIAL}");
    staged.formula(&staged.generated(&url, "v0.1.0-rc.2"));
    staged.assert_formula_refused("its version is 0.1.0-rc.2, not 0.1.0-rc.1");
    let other_downloads = staged
        .generated(&url, "v0.1.0-rc.2")
        .replace("version \"0.1.0-rc.2\"", "version \"0.1.0-rc.1\"");
    staged.formula(&other_downloads);
    staged.assert_formula_refused("is not a staged archive under");
}

#[test]
fn an_upstream_url_on_a_fork_is_refused_before_homebrew() {
    let staged = Staged::new(FORK);
    staged.formula(&staged.generated(&format!("https://github.com/{OFFICIAL}"), TAG));
    staged.assert_formula_refused("is not a staged archive under https://github.com/Example/");

    // One of the four, for a target other than the runner's.
    let staged = Staged::new(FORK);
    let path = format!("releases/download/{TAG}/{}", archive(TARGETS[0]));
    staged.edited(&format!("{FORK}/{path}"), &format!("{OFFICIAL}/{path}"));
    staged.assert_formula_refused("is not a staged archive under https://github.com/Example/");
}

#[test]
fn a_digest_other_than_the_staged_files_is_refused_for_every_target() {
    for target in TARGETS {
        let staged = Staged::new(OFFICIAL);
        let sum = sha256(&staged.asset(&archive(target)));
        staged.edited(&sum, &"0".repeat(64));
        staged.assert_formula_refused(&format!("the SHA-256 of the staged {}", archive(target)));
    }
}

#[test]
fn a_formula_that_is_not_exactly_the_staged_release_is_refused() {
    let native = archive(NATIVE);
    let url = |name: &str| {
        format!("url \"https://github.com/{OFFICIAL}/releases/download/{TAG}/{name}\"")
    };
    for (from, to, detail) in [
        (
            url(&native),
            String::new(),
            "is not one the check can judge",
        ),
        (
            url(&native),
            url("source.tar.gz"),
            "is not a staged archive",
        ),
        (url(&native), url(&archive(TARGETS[0])), "more than once"),
        (
            url(&native),
            url(&native).replace('"', "'"),
            "is not one the check can judge",
        ),
        (
            url(&native),
            format!("mirror \"x\"\n{}", url(&native)),
            "is not one the check can judge",
        ),
        (
            url(&native),
            format!("{}\n", url(&native)),
            "no sha256 follows",
        ),
        (
            format!("  version \"{VERSION}\"\n"),
            String::new(),
            "it does not state one version",
        ),
    ] {
        let staged = Staged::new(OFFICIAL);
        staged.edited(&from, &to);
        staged.assert_formula_refused(detail);
    }

    let staged = Staged::new(OFFICIAL);
    let sum = sha256(&staged.asset(&native));
    staged.edited(
        &format!("      {}\n      sha256 \"{sum}\"\n", url(&native)),
        "",
    );
    staged.assert_formula_refused(&format!("it does not name {native}"));

    for name in [native.as_str(), "winter-workspace.rb"] {
        let staged = Staged::new(OFFICIAL);
        std::fs::remove_file(staged.asset(name)).unwrap();
        staged.assert_fails(&staged.run(), TAG, "staged", name);
        assert_eq!(staged.recorded("brew"), "");
    }
}

#[test]
fn each_failed_step_ends_the_run_and_is_named() {
    // The fault of `brew`, the step it fails, and how many of the lifecycle's calls were made.
    for (fault, step, calls) in [
        ("fail --prefix", "homebrew", 0),
        ("fail tap-new", "tap", 1),
        ("fail --repository", "tap", 1),
        ("fail install", "install", 2),
        ("no binary after install", "install", 2),
        ("fail upgrade", "upgrade", 3),
        ("no binary after upgrade", "help", 3),
        ("fail uninstall", "uninstall", 4),
        ("binary remains", "uninstall", 4),
        ("cache removed", "marker", 4),
        ("cache write", "marker", 4),
        ("fail untap", "untap", 5),
        ("tap remains", "untap", 5),
    ] {
        let staged = Staged::new(FORK);
        staged.fault(fault);
        staged.assert_fails(&staged.run(), TAG, step, "");
        assert_eq!(staged.changes(), LIFECYCLE[..calls], "{fault}");
    }
    for (fault, step) in [
        ("wrong-version", "version"),
        ("version-fails", "version"),
        ("wrong-help", "help"),
        ("help-fails", "help"),
    ] {
        let staged = Staged::packaging(OFFICIAL, fault);
        staged.assert_fails(&staged.run(), TAG, step, "");
        assert_eq!(staged.changes(), LIFECYCLE[..3], "{fault}");
    }
}

#[test]
fn the_workflow_reads_only_and_covers_each_target_on_its_native_runner() {
    let text = std::fs::read_to_string(repository_file(".github/workflows/release-formula.yml"))
        .expect("the workflow");
    let (head, job) = text.split_once("\npermissions:\n").expect("permissions");
    assert!(head.ends_with(
        "\non:\n  workflow_call:\n    inputs:\n      plan:\n        required: true\n        type: string\n"
    ));
    assert!(job.starts_with("  contents: read\n\njobs:\n"), "{job}");
    for word in [
        "permissions",
        "secrets",
        "github.token",
        "GH_TOKEN",
        "continue-on-error",
    ] {
        assert!(!job.contains(word), "{word}");
    }
    let values = |key: &str| -> Vec<&str> {
        job.lines()
            .filter_map(|line| line.trim().strip_prefix(key))
            .collect()
    };
    let matrix: Vec<_> = values("- target: ")
        .into_iter()
        .zip(values("runner: "))
        .collect();
    assert_eq!(
        matrix,
        [
            ("aarch64-apple-darwin", "macos-15"),
            ("aarch64-unknown-linux-musl", "ubuntu-24.04-arm"),
            ("x86_64-apple-darwin", "macos-15-intel"),
            ("x86_64-unknown-linux-musl", "ubuntu-24.04"),
        ]
    );
    assert_eq!(values("runs-on: "), ["${{ matrix.runner }}"]);
    // Every target's archive, not the runner's alone.
    assert_eq!(values("pattern: "), ["artifacts-build-*"]);
    assert!(job.ends_with(
        "      - run: ./scripts/release-formula.sh \"$RUNNER_TEMP/staged\" \"$TAG\"\n        env:\n          \
         TAG: ${{ github.ref_name }}\n"
    ));
    for action in values("- uses: ") {
        let (_, revision) = action.split_once('@').expect("a revision");
        let commit = revision.split(' ').next().unwrap();
        assert!(
            commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "{action}"
        );
    }
}
