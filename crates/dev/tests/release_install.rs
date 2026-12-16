//! `scripts/release-install.sh`, the clean install probe, run against a stand-in `winter` launcher of either
//! generation and a local archive holding a stand-in `winter-workspace`. No test installs a real binary or
//! reaches the network: every file the probe and the stand-ins touch is in the test's own tree.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use winter_workspace_test_support::{Exit, Observation, TempTree, invoke};

const VERSION: &str = "0.1.0-rc.1";
const TARGET: &str = "x86_64-unknown-linux-gnu";
const FORK: &str = "Example/Workspace-Fork";
const FORK_LOWER: &str = "example/workspace-fork";

/// What every child of the probe may see; a rehearsal install alone adds the repository override.
const PERMITTED: [&str; 7] = [
    "HOME",
    "LANG",
    "LC_ALL",
    "PATH",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Generation {
    /// Manages versions: takes `--offline`, and the probe routes through `winter --offline workspace`.
    Managed,
    /// Dispatches `winter workspace` from the cache, already offline.
    Earlier,
}

/// What the archived `winter-workspace` does wrong, if anything.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Build {
    Good,
    WrongHelp,
    WrongVersion,
    NoContext,
    NoTmuxProvider,
}

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// The stand-in `winter-workspace`: `marker` makes a different build reporting the same version.
fn workspace_stand_in(calls: &Path, build: Build, marker: &str) -> String {
    let help = if build == Build::WrongHelp {
        "Usage: something-else\n"
    } else {
        "Usage: winter-workspace [COMMAND]\n  context  Read built-in guidance\n"
    };
    let version = if build == Build::WrongVersion {
        "0.0.9"
    } else {
        VERSION
    };
    let context = if build == Build::NoContext {
        "echo 'unknown command' >&2; exit 2"
    } else {
        "echo '{\"id\":\"root\",\"next\":[],\"text\":\"guidance\",\"title\":\"Workspace guidance\"}'"
    };
    let providers = if build == Build::NoTmuxProvider {
        "docker process-compose"
    } else {
        "docker process-compose tmux"
    };
    format!(
        r#"#!/bin/sh
# build {marker}
echo "exe $*" >> '{calls}/exe'
case "$1" in
--help) printf '{help}' ;;
--version) echo 'winter-workspace {version}' ;;
context) {context} ;;
service)
    names=$(for p in {providers}; do
        f=.winter/config/service-$p/config.toml
        [ -f "$f" ] && sed -n "s/^name = '\(.*\)'$/workspace\/\1/p" "$f"
    done | LC_ALL=C sort | sed 's/.*/"&"/' | paste -sd, -)
    echo "{{\"services\":[$names]}}" ;;
*) exit 2 ;;
esac
"#,
        calls = calls.display(),
    )
}

/// The stand-in launcher. It reads its fault from `<stand-in>/fault` at each call and records every call, with
/// its environment, under `calls/launcher`.
fn launcher_stand_in(tree: &Path, generation: Generation) -> String {
    let help = match generation {
        Generation::Managed => "usage: winter [-v | --offline]... <command>",
        Generation::Earlier => "usage: winter <command>",
    };
    let offline = match generation {
        Generation::Managed => "[ \"$1\" = --offline ] && shift",
        Generation::Earlier => ":",
    };
    format!(
        r#"#!/bin/sh
fault=$(cat '{t}/bin/stand-in/fault')
{{ echo "call $*"; env | grep -v '^\(PWD\|SHLVL\|_\|OLDPWD\)=' | LC_ALL=C sort | sed 's/^/  env /'; }} >> '{t}/calls/launcher'
{offline}
case "$1" in
--version) echo 'winter 1.9.0' ;;
--help) echo '{help}' ;;
install)
    [ "$fault" = install-fails ] && {{ echo "workspace $3 failed"; exit 1; }}
    home=$XDG_CACHE_HOME
    if [ -n "${{WINTER_WORKSPACE_RELEASE_REPO:-}}" ]; then
        repo=$(printf '%s' "$WINTER_WORKSPACE_RELEASE_REPO" | tr 'A-Z' 'a-z')
        home=$XDG_CACHE_HOME/winter/rehearsals/$repo
        reported_repo=$repo
        reported_home=$home
        [ "$fault" = wrong-repo ] && reported_repo=someone/else
        [ "$fault" = wrong-home ] && reported_home=$XDG_CACHE_HOME/elsewhere
        echo "winter: workspace rehearsal from $reported_repo; XDG_CACHE_HOME=$reported_home" >&2
        if [ "$fault" = ordinary-cache ]; then
            mkdir -p "$XDG_CACHE_HOME/winter/versions/workspace" && : > "$XDG_CACHE_HOME/winter/versions/workspace/stray"
        fi
    fi
    entry=$home/winter/versions/workspace/$3/{target}
    mkdir -p "$entry"
    source='{t}/bin/published/winter-workspace'
    [ "$fault" = substituted ] && source='{t}/bin/published/other-build'
    cp "$source" "$entry/winter-workspace"
    chmod +x "$entry/winter-workspace"
    handoff=1
    [ "$fault" = bad-manifest ] && handoff=2
    printf 'role = "workspace"\nversion = "%s"\ntarget = "{target}"\nhandoff = %s\nexecutable = "winter-workspace"\n' "$3" "$handoff" > "$entry/component.toml"
    if [ "$fault" = cached ]; then echo "workspace $3 already cached"; else echo "workspace $3 fetched"; fi ;;
workspace)
    shift
    grep -q '^workspace = "{version}"$' .winterrc || {{ echo 'winter: no selection' >&2; exit 127; }}
    entry=$XDG_CACHE_HOME/winter/versions/workspace/{version}/{target}
    [ "$fault" = miss ] && {{ echo "winter: cannot run workspace: {version} is not cached" >&2; exit 127; }}
    [ -x "$entry/winter-workspace" ] || {{ echo "winter: cannot run workspace: not cached" >&2; exit 127; }}
    [ "$fault" = selection ] && [ "$1" = service ] && printf '[versions]\nworkspace = "0.0.1"\n' > .winterrc
    [ "$fault" = user-default ] && mkdir -p "$XDG_CONFIG_HOME/winter" && echo 'workspace = "{version}"' > "$XDG_CONFIG_HOME/winter/defaults.toml"
    [ "$fault" = warns ] && [ "$1" = service ] && echo 'winter: notice' >&2
    exec "$entry/winter-workspace" "$@" ;;
*) exit 2 ;;
esac
"#,
        t = tree.display(),
        target = TARGET,
        version = VERSION,
    )
}

struct Probe {
    tree: TempTree,
}

impl Probe {
    fn new(generation: Generation, build: Build) -> Self {
        let tree = TempTree::new().expect("a tree");
        let root = tree.root().to_path_buf();
        let calls = root.join("calls");
        let staging = root
            .join("bin/staging")
            .join(format!("winter-workspace-{TARGET}"));
        tree.executable(
            &staging.join("winter-workspace"),
            &workspace_stand_in(&calls, build, "release"),
        )
        .unwrap();
        std::fs::write(
            staging.join("component.toml"),
            "handoff = 1\nexecutable = \"winter-workspace\"\n",
        )
        .unwrap();
        tree.executable(
            &root.join("bin/published/winter-workspace"),
            &workspace_stand_in(&calls, build, "release"),
        )
        .unwrap();
        tree.executable(
            &root.join("bin/published/other-build"),
            &workspace_stand_in(&calls, build, "other"),
        )
        .unwrap();
        tree.executable(
            &root.join("bin/stand-in/winter"),
            &launcher_stand_in(&root, generation),
        )
        .unwrap();
        std::fs::write(root.join("bin/stand-in/fault"), "").unwrap();
        let archive = root.join("bin/published/archive.tar.xz");
        let mut pack = tree.invocation(Path::new("/bin/sh"));
        pack.args = vec![
            "-c".into(),
            "tar -cJf \"$1\" -C \"$2\" \"winter-workspace-$3\"".into(),
            "pack".into(),
            archive.clone().into(),
            root.join("bin/staging").into(),
            TARGET.into(),
        ];
        let packed = invoke(pack).expect("tar runs");
        assert_eq!(
            packed.exit,
            Exit::Code(0),
            "{}",
            String::from_utf8_lossy(&packed.stderr)
        );
        Probe { tree }
    }

    fn fault(&self, fault: &str) {
        std::fs::write(self.tree.root().join("bin/stand-in/fault"), fault).unwrap();
    }

    fn run(&self, rehearsal: Option<&str>) -> Observation {
        let root = self.tree.root();
        let mut invocation = self.tree.invocation(Path::new("/bin/sh"));
        let mut args: Vec<OsString> = vec![
            repository_root().join("scripts/release-install.sh").into(),
            root.join("bin/stand-in/winter").into(),
            VERSION.into(),
            TARGET.into(),
            root.join("bin/published/archive.tar.xz").into(),
        ];
        if let Some(fork) = rehearsal {
            args.push("--rehearsal-repo".into());
            args.push(fork.into());
        }
        invocation.args = args;
        // Nothing of the caller's may reach a child: credentials, overrides, launcher settings.
        invocation.env.set("GITHUB_TOKEN", "secret");
        invocation
            .env
            .set("WINTER_WORKSPACE_RELEASE_REPO", "leaked/override");
        invocation.env.set("WINTER_OFFLINE", "0");
        invocation
            .env
            .set("GITHUB_SHA", "0123456789abcdef0123456789abcdef01234567");
        let observed = invoke(invocation).expect("the probe runs");
        let tmp: Vec<_> = std::fs::read_dir(root.join("tmp")).unwrap().collect();
        assert!(tmp.is_empty(), "the scratch tree was left behind");
        observed
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.tree.root().join("calls").join(name)).unwrap_or_default()
    }

    /// The launcher's calls, each with the environment it saw.
    fn launcher_calls(&self) -> Vec<(String, Vec<String>)> {
        let mut calls: Vec<(String, Vec<String>)> = Vec::new();
        for line in self.read("launcher").lines() {
            if let Some(env) = line.strip_prefix("  env ") {
                calls.last_mut().unwrap().1.push(env.to_string());
            } else {
                calls.push((line.trim_start_matches("call ").to_string(), Vec::new()));
            }
        }
        calls
    }

    fn dispatches(&self) -> usize {
        self.launcher_calls()
            .iter()
            .filter(|(args, _)| args.contains("workspace") && !args.starts_with("install"))
            .count()
    }
}

fn stdout(observed: &Observation) -> String {
    String::from_utf8_lossy(&observed.stdout).into_owned()
}

fn stderr(observed: &Observation) -> String {
    String::from_utf8_lossy(&observed.stderr).into_owned()
}

/// Asserts the probe failed at `step` without any launch of the installed binary.
fn assert_fails_before_launch(probe: &Probe, observed: &Observation, step: &str) {
    assert_eq!(observed.exit, Exit::Code(1), "{}", stderr(observed));
    assert!(
        stderr(observed).starts_with(&format!("release-install: {TARGET} {VERSION}: {step}: ")),
        "{}",
        stderr(observed)
    );
    assert_eq!(probe.dispatches(), 0, "{:?}", probe.launcher_calls());
    assert_eq!(probe.read("exe"), "", "the installed binary was launched");
}

fn assert_fails_at(observed: &Observation, step: &str) {
    assert_eq!(observed.exit, Exit::Code(1), "{}", stderr(observed));
    assert!(
        stderr(observed).starts_with(&format!("release-install: {TARGET} {VERSION}: {step}: ")),
        "{}",
        stderr(observed)
    );
}

fn assert_passes(generation: Generation, rehearsal: Option<&str>) {
    let probe = Probe::new(generation, Build::Good);
    let observed = probe.run(rehearsal);
    assert_eq!(observed.exit, Exit::Code(0), "{}", stderr(&observed));
    let route = match generation {
        Generation::Managed => "--offline workspace",
        Generation::Earlier => "workspace",
    };
    let out = stdout(&observed);
    let repository = rehearsal.map_or("c5xlabs/winter-workspace", |_| FORK_LOWER);
    assert!(out.contains(&format!("repository={repository}\n")), "{out}");
    assert!(out.contains(&format!("tag=v{VERSION}\n")), "{out}");
    assert!(out.contains(&format!("target={TARGET}\n")), "{out}");
    assert!(
        out.contains("commit=0123456789abcdef0123456789abcdef01234567\n"),
        "{out}"
    );
    assert!(out.contains("launcher=winter 1.9.0\n"), "{out}");
    assert!(
        out.contains(&format!("bin/stand-in/winter {route}\n")),
        "{out}"
    );
    assert!(out.contains("archive_sha256="), "{out}");
    assert!(out.contains("direct=pass\nrouted=pass\n"), "{out}");

    let calls = probe.launcher_calls();
    let args: Vec<&str> = calls.iter().map(|(args, _)| args.as_str()).collect();
    let routed = |rest: &str| format!("{route} {rest}");
    assert_eq!(
        args,
        [
            "--version".to_string(),
            "--help".to_string(),
            format!("install workspace {VERSION}"),
            routed("--help"),
            routed("--version"),
            routed("context --json"),
            routed("service catalog"),
        ]
    );
    let probe_root = probe.tree.root().join("tmp");
    for (args, env) in &calls {
        let install = args.starts_with("install");
        for variable in env {
            let key = variable.split('=').next().unwrap();
            let override_allowed =
                install && rehearsal.is_some() && key == "WINTER_WORKSPACE_RELEASE_REPO";
            assert!(
                PERMITTED.contains(&key) || override_allowed,
                "{args}: {variable}"
            );
        }
        if install && rehearsal.is_some() {
            assert!(
                env.contains(&format!("WINTER_WORKSPACE_RELEASE_REPO={FORK_LOWER}")),
                "{env:?}"
            );
        }
        let cache = env
            .iter()
            .find_map(|v| v.strip_prefix("XDG_CACHE_HOME="))
            .unwrap();
        assert!(Path::new(cache).starts_with(&probe_root), "{cache}");
        if !install && rehearsal.is_some() && args.contains("workspace") {
            assert!(
                cache.ends_with(&format!("/cache/winter/rehearsals/{FORK_LOWER}")),
                "{cache}"
            );
        } else {
            assert!(cache.ends_with("/cache"), "{cache}");
        }
    }
    assert_eq!(
        probe.read("exe"),
        "exe --help\nexe --version\nexe --help\nexe --version\nexe context --json\nexe service catalog\n"
    );
}

#[test]
fn a_managed_launcher_passes_an_official_install() {
    assert_passes(Generation::Managed, None);
}

#[test]
fn an_earlier_launcher_passes_an_official_install() {
    assert_passes(Generation::Earlier, None);
}

#[test]
fn a_managed_launcher_passes_a_rehearsal() {
    assert_passes(Generation::Managed, Some(FORK));
}

#[test]
fn an_earlier_launcher_passes_a_rehearsal() {
    assert_passes(Generation::Earlier, Some(FORK));
}

#[test]
fn install_faults_stop_before_any_launch() {
    for (fault, rehearsal, step) in [
        ("install-fails", None, "install"),
        ("cached", None, "install"),
        ("substituted", None, "entry"),
        ("bad-manifest", None, "manifest"),
        ("install-fails", Some(FORK), "install"),
        ("wrong-repo", Some(FORK), "rehearsal-home"),
        ("wrong-home", Some(FORK), "rehearsal-home"),
        ("ordinary-cache", Some(FORK), "rehearsal-cache"),
        ("substituted", Some(FORK), "entry"),
    ] {
        for generation in [Generation::Managed, Generation::Earlier] {
            let probe = Probe::new(generation, Build::Good);
            probe.fault(fault);
            let observed = probe.run(rehearsal);
            assert_fails_before_launch(&probe, &observed, step);
        }
    }
}

#[test]
fn launch_faults_fail_the_probe() {
    for (fault, step) in [
        ("miss", "routed-help"),
        ("selection", "selection"),
        ("user-default", "user-default"),
        ("warns", "routed-catalog"),
    ] {
        for generation in [Generation::Managed, Generation::Earlier] {
            let probe = Probe::new(generation, Build::Good);
            probe.fault(fault);
            assert_fails_at(&probe.run(None), step);
        }
    }
}

#[test]
fn a_faulty_build_fails_the_probe() {
    for (build, step) in [
        (Build::WrongHelp, "direct-help"),
        (Build::WrongVersion, "direct-version"),
        (Build::NoContext, "routed-context"),
        (Build::NoTmuxProvider, "routed-catalog"),
    ] {
        let probe = Probe::new(Generation::Managed, build);
        assert_fails_at(&probe.run(Some(FORK)), step);
    }
}

#[test]
fn invalid_arguments_create_nothing() {
    let probe = Probe::new(Generation::Managed, Build::Good);
    let observed = probe.run(Some("https://github.com/x/y"));
    assert_fails_at(&observed, "arguments");
    assert!(probe.launcher_calls().is_empty());
}
