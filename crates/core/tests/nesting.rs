//! `Nesting` against a stand-in `winter-workspace` in the `bin/` of an isolated tree: the refusals made before a child
//! starts, the status read that verifies a child, the state read from it, and the commands run in it.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use winter_workspace_core::{
    CHAIN, Nesting, NoTrace, OsFiles, OsPrograms, PinPorts, ProcessEnv, RepoError, RepoMessage,
};
use winter_workspace_test_support::TempTree;

const STATUS_CALL: &str = "status --json";

/// An outer workspace at `workspace/` of a tree and the nested one at `workspace/alpha/child`, with a stand-in `winter-workspace` that
/// notes each start. A status read writes the document and ends as the test last set; any other call also notes
/// each of its arguments apart and runs what the test last set for a command.
struct Fixture {
    tree: TempTree,
    own: PathBuf,
    child: PathBuf,
}

fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let own = tree.workspace_dir();
    let child = own.join("alpha/child");
    fs::create_dir_all(child.join(".winter")).expect("the child");
    fs::write(child.join(".winter/config.toml"), "").expect("the child's config");
    let fixture = Fixture { tree, own, child };
    let script = format!(
        "#!/bin/sh\n\
         printf '%s|%s\\n' \"$(pwd -P)\" \"$*\" >>'{calls}/winter'\n\
         env >'{calls}/winter-env'\n\
         if [ \"$*\" != '{STATUS_CALL}' ]; then\n\
         printf '[%s]\\n' \"$@\" >'{calls}/winter-args'\n\
         . '{root}/command'\n\
         fi\n\
         cat '{root}/document'\n\
         echo ' the child says why ' >&2\n\
         . '{root}/ending'\n",
        calls = fixture.tree.root().join("calls").display(),
        root = fixture.tree.root().display(),
    );
    let stand_in = fixture.tree.root().join("bin/winter-workspace");
    fixture
        .tree
        .executable(&stand_in, &script)
        .expect("a stand-in winter-workspace");
    fixture.writes(&document(&fixture.child));
    fixture.ends("exit 0");
    fixture.commands("exit 0");
    fixture
}

/// A status document of schema version 1 of the workspace `root` that holds nothing.
fn document(root: &Path) -> Value {
    json!({
        "schema_version": 1,
        "workspace": {"root_path": root},
        "environments": [],
        "projects": [],
        "standalones": [],
    })
}

impl Fixture {
    fn writes(&self, document: &Value) {
        self.writes_text(&document.to_string());
    }

    fn writes_text(&self, text: &str) {
        fs::write(self.tree.root().join("document"), text).expect("the document");
    }

    /// What the stand-in does when started for anything but a status read, as shell that ends it.
    fn commands(&self, script: &str) {
        fs::write(self.tree.root().join("command"), script).expect("the command");
    }

    /// The lines `run` of `args` in the child delivers, and the returncode it answers.
    fn run(&self, nesting: &Nesting<'_>, args: &[&str]) -> (Vec<String>, i32) {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        let mut lines = Vec::new();
        let code = nesting
            .run(&self.child, &args, &mut |line| lines.push(line.to_owned()))
            .expect("a run");
        (lines, code)
    }

    /// How the status read of the stand-in ends, as a line of shell.
    fn ends(&self, line: &str) {
        fs::write(self.tree.root().join("ending"), line).expect("the ending");
    }

    /// The environment of the outer invocation: the pinned one with each of `extra` set.
    fn env(&self, extra: &[(&str, &str)]) -> ProcessEnv {
        let mut pinned = self.tree.env();
        for (name, value) in extra {
            pinned.set(name, value);
        }
        ProcessEnv::from_vars(
            pinned
                .variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        )
    }

    fn nested<T>(&self, env: &ProcessEnv, work: impl FnOnce(&Nesting<'_>) -> T) -> T {
        self.nested_from(&self.own, env, work)
    }

    /// As [`Fixture::nested`], with the invocation's workspace root spelled `own`.
    fn nested_from<T>(
        &self,
        own: &Path,
        env: &ProcessEnv,
        work: impl FnOnce(&Nesting<'_>) -> T,
    ) -> T {
        let programs = OsPrograms::new(env, false);
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        work(&Nesting::new(&ports, env, own))
    }

    /// Each start of the stand-in: its working directory and its arguments.
    fn starts(&self) -> Vec<String> {
        fs::read_to_string(self.tree.root().join("calls/winter"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn status_start(&self) -> String {
        format!("{}|{STATUS_CALL}", self.child.display())
    }

    /// The refusal of one verification of the child by a fresh value.
    fn refused(&self, env: &ProcessEnv) -> RepoError {
        let error = self
            .nested(env, |nesting| nesting.ensure_verified(&self.child))
            .expect_err("a refusal");
        assert_eq!(error.cwd.as_deref(), Some(self.child.as_path()));
        *error
    }

    fn verify(&self) {
        let env = self.env(&[]);
        self.nested(&env, |nesting| nesting.ensure_verified(&self.child))
            .expect("a verified child");
    }
}

#[test]
fn a_status_that_ends_with_0_or_1_verifies() {
    let fixture = fixture();
    for ending in ["exit 0", "exit 1"] {
        fixture.ends(ending);

        fixture.verify();
    }

    assert_eq!(fixture.starts(), vec![fixture.status_start(); 2]);
}

#[test]
fn a_status_that_ends_otherwise_fails_with_the_call_and_the_childs_stderr() {
    let fixture = fixture();
    for (ending, exit) in [("exit 2", 2), ("kill -KILL $$", -9)] {
        fixture.ends(ending);

        let error = fixture.refused(&fixture.env(&[]));

        assert_eq!(
            error,
            RepoError {
                message: RepoMessage::NestedStatusFailed {
                    root: fixture.child.clone()
                },
                program: Some("winter-workspace".to_owned()),
                subcommand: Some("status".to_owned()),
                args: vec!["--json".to_owned()],
                cwd: Some(fixture.child.clone()),
                exit: Some(exit),
                stderr: Some("the child says why".to_owned()),
            }
        );
    }
}

#[test]
fn output_that_is_not_json_is_refused_as_such() {
    let fixture = fixture();
    for text in ["", "ready", "{\"schema_version\": 1} trailing"] {
        fixture.writes_text(text);

        let error = fixture.refused(&fixture.env(&[]));

        assert!(
            matches!(&error.message, RepoMessage::NestedStatusNotJson { root, .. } if *root == fixture.child),
            "{text:?}: {error:?}"
        );
    }
}

#[test]
fn a_document_that_is_not_of_schema_version_1_is_refused_for_its_shape() {
    let fixture = fixture();
    let mut newer = document(&fixture.child);
    newer["schema_version"] = json!(2);
    let mut partial = document(&fixture.child);
    partial["projects"] = json!({});
    for (written, expected) in [
        (newer, "has schema_version 2; expected 1"),
        (partial, "projects is an object; expected an array"),
    ] {
        fixture.writes(&written);

        let error = fixture.refused(&fixture.env(&[]));

        assert_eq!(
            error.message,
            RepoMessage::NestedStatusShape {
                root: fixture.child.clone(),
                detail: expected.to_owned(),
            }
        );
    }
}

#[test]
fn a_document_that_does_not_report_the_childs_root_is_a_mismatch() {
    let fixture = fixture();
    let own = fixture.own.display().to_string();
    // A relative path that would name the child if it were read from `/`.
    let relative = fixture.child.display().to_string()[1..].to_owned();
    for (workspace, reported) in [
        (json!({"root_path": own}), Some(own.clone())),
        (json!({"root_path": relative}), Some(relative.clone())),
        (json!({}), None),
        (json!({"root_path": 7}), None),
    ] {
        let mut written = document(&fixture.child);
        written["workspace"] = workspace;
        fixture.writes(&written);

        let error = fixture.refused(&fixture.env(&[]));

        assert_eq!(
            error.message,
            RepoMessage::NestedRootMismatch {
                root: fixture.child.clone(),
                reported,
            }
        );
    }
}

#[test]
fn a_root_reported_through_a_link_to_the_child_verifies() {
    let fixture = fixture();
    let link = fixture.own.join("via");
    symlink(&fixture.child, &link).expect("a link");
    fixture.writes(&document(&link));

    fixture.verify();
}

#[test]
fn no_workspace_binary_on_the_path_is_not_started() {
    let fixture = fixture();
    let empty = fixture.tree.root().join("home").display().to_string();

    let error = fixture.refused(&fixture.env(&[("PATH", &empty)]));

    assert!(
        matches!(
            &error.message,
            RepoMessage::NestedNotStarted { command, root, .. }
                if command == "winter-workspace status --json" && *root == fixture.child
        ),
        "{error:?}"
    );
    assert_eq!(fixture.starts(), Vec::<String>::new());
}

#[test]
fn the_preflight_refuses_in_order_and_starts_nothing() {
    let fixture = fixture();
    let own = fixture.own.display().to_string();
    let child = fixture.child.display().to_string();
    let both = format!("{own}:{child}");
    let on_chain = |chain: &str| fixture.refused(&fixture.env(&[(CHAIN, chain)])).message;
    let own_on_chain = RepoMessage::OwnRootOnChain {
        own: fixture.own.clone(),
        root: fixture.child.clone(),
    };
    let root_on_chain = RepoMessage::RootOnChain {
        root: fixture.child.clone(),
    };

    assert_eq!(on_chain(&own), own_on_chain);
    assert_eq!(on_chain(&child), root_on_chain);
    assert_eq!(on_chain(&both), own_on_chain);
    fs::remove_file(fixture.child.join(".winter/config.toml")).expect("no marker");
    assert_eq!(on_chain(&child), root_on_chain);
    assert_eq!(
        fixture.refused(&fixture.env(&[])).message,
        RepoMessage::NoNestedConfig {
            root: fixture.child.clone()
        }
    );
    assert_eq!(fixture.starts(), Vec::<String>::new());
}

#[test]
fn a_link_to_a_root_on_the_chain_is_refused() {
    let fixture = fixture();
    let link = fixture.own.join("via");
    symlink(&fixture.child, &link).expect("a link");
    let env = fixture.env(&[(CHAIN, &fixture.child.display().to_string())]);

    let error = fixture
        .nested(&env, |nesting| nesting.state(&link))
        .expect_err("a refusal");

    assert_eq!(error.message, RepoMessage::RootOnChain { root: link });
    assert_eq!(fixture.starts(), Vec::<String>::new());
}

#[test]
fn a_verified_root_is_not_read_again_while_state_reads_each_time() {
    let fixture = fixture();
    let env = fixture.env(&[]);

    fixture.nested(&env, |nesting| {
        for _ in 0..2 {
            nesting.ensure_verified(&fixture.child).expect("verified");
        }
        assert_eq!(fixture.starts().len(), 1);
        for reads in [2, 3] {
            nesting.state(&fixture.child).expect("a state");
            assert_eq!(fixture.starts().len(), reads);
        }
    });
    fixture.verify();

    assert_eq!(fixture.starts().len(), 4);
}

#[test]
fn the_read_of_a_state_verifies_and_a_failed_read_does_not() {
    let fixture = fixture();
    let env = fixture.env(&[]);

    fixture.nested(&env, |nesting| {
        fixture.ends("exit 2");
        let error = nesting
            .ensure_verified(&fixture.child)
            .expect_err("a failure");
        assert!(
            matches!(error.message, RepoMessage::NestedStatusFailed { .. }),
            "{error:?}"
        );
        fixture.ends("exit 0");
        nesting.state(&fixture.child).expect("a state");
        nesting.ensure_verified(&fixture.child).expect("verified");
    });

    assert_eq!(fixture.starts().len(), 2);
}

#[test]
fn a_rejected_document_leaves_the_root_unverified() {
    let fixture = fixture();
    let env = fixture.env(&[]);
    let mismatch = document(&fixture.own);
    let mut partial = document(&fixture.child);
    partial["projects"] = json!({});

    for rejected in [mismatch, partial] {
        fixture.writes(&rejected);
        let before = fixture.starts().len();

        fixture.nested(&env, |nesting| {
            let first = nesting
                .ensure_verified(&fixture.child)
                .expect_err("a refusal");
            let second = nesting
                .ensure_verified(&fixture.child)
                .expect_err("a refusal again");
            assert_eq!(first, second);
        });

        assert_eq!(fixture.starts().len(), before + 2, "{rejected}");
    }
}

#[test]
fn an_own_root_reached_through_a_link_is_resolved() {
    let fixture = fixture();
    let link = fixture.tree.root().join("home/own");
    symlink(&fixture.own, &link).expect("a link");

    let env = fixture.env(&[(CHAIN, &fixture.own.display().to_string())]);
    let error = fixture
        .nested_from(&link, &env, |nesting| {
            nesting.ensure_verified(&fixture.child)
        })
        .expect_err("a refusal");
    assert_eq!(
        error.message,
        RepoMessage::OwnRootOnChain {
            own: fixture.own.clone(),
            root: fixture.child.clone(),
        }
    );

    fixture
        .nested_from(&link, &fixture.env(&[]), |nesting| {
            nesting.ensure_verified(&fixture.child)
        })
        .expect("verified");
    let seen = fs::read_to_string(fixture.tree.root().join("calls/winter-env"))
        .expect("the environment of the stand-in");
    let chain = format!("{CHAIN}={}", fixture.own.display());
    assert!(seen.lines().any(|line| line == chain), "{seen}");
}

#[test]
fn one_value_serves_the_threads_of_a_fan_out() {
    let fixture = fixture();
    let env = fixture.env(&[]);

    fixture.nested(&env, |nesting| {
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| nesting.ensure_verified(&fixture.child).expect("verified"));
            }
        });
        let reads = fixture.starts().len();
        nesting.ensure_verified(&fixture.child).expect("verified");
        assert_eq!(fixture.starts().len(), reads);
    });
}

#[test]
fn the_state_is_that_of_the_childs_document() {
    let fixture = fixture();
    let mut written = document(&fixture.child);
    written["environments"] = json!([{"name": "beta", "worktrees": []}]);
    fixture.writes(&written);
    fixture.ends("exit 1");

    let state = fixture
        .nested(&fixture.env(&[]), |nesting| nesting.state(&fixture.child))
        .expect("a state");

    assert_eq!(state.env_count(), 1);
    assert_eq!(state.envs[0].name, "beta");
    assert_eq!(state.checkouts, Vec::<String>::new());
}

#[test]
fn a_declared_standalone_on_disk_that_the_document_leaves_out_is_of_unknown_state() {
    let fixture = fixture();
    let child = &fixture.child;
    fs::write(
        child.join(".winter/config.toml"),
        "[[standalone_repository]]\nname = 'seen'\n\
         [[standalone_repository]]\nname = 'tools'\npath = '.winter/ext/tools'\n\
         [[standalone_repository]]\nurl = 'https://fixture.invalid/ctx.git'\n\
         [[standalone_repository]]\nname = 'absent'\n",
    )
    .expect("the shared file");
    fs::write(
        child.join(".winter/config.local.toml"),
        "[[standalone_repository]]\nname = 'mine'\n",
    )
    .expect("the local file");
    for held in ["seen", ".winter/ext/tools", "ctx", "mine"] {
        fs::create_dir_all(child.join(held)).expect("a checkout");
    }
    let mut written = document(child);
    written["standalones"] = json!([
        {"repo": "seen", "dirty": 0, "ahead_origin": 0, "local_only_commits": 0, "stashes": 0}
    ]);
    fixture.writes(&written);

    let state = fixture
        .nested(&fixture.env(&[]), |nesting| nesting.state(child))
        .expect("a state");

    assert_eq!(
        state.checkouts,
        [
            "standalone tools (state unknown)",
            "standalone ctx (state unknown)",
            "standalone mine (state unknown)",
        ]
    );
}

#[test]
fn a_child_config_file_that_cannot_be_read_fails_the_state() {
    for file in [".winter/config.toml", ".winter/config.local.toml"] {
        let fixture = fixture();
        let path = fixture.child.join(file);
        fs::write(&path, "standalone_repository = [\n").expect("a broken file");

        let error = fixture
            .nested(&fixture.env(&[]), |nesting| nesting.state(&fixture.child))
            .expect_err("a refusal");

        assert!(
            matches!(
                &error.message,
                RepoMessage::NestedConfigUnreadable { path: named, .. } if *named == path
            ),
            "{error:?}"
        );
        assert_eq!(error.cwd.as_deref(), Some(fixture.child.as_path()));
    }
}

#[test]
fn a_child_config_file_without_read_permission_fails_the_state() {
    let fixture = fixture();
    let path = fixture.child.join(".winter/config.local.toml");
    fs::write(&path, "").expect("the local file");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("closed");

    let error = fixture
        .nested(&fixture.env(&[]), |nesting| nesting.state(&fixture.child))
        .expect_err("a refusal");

    assert!(
        matches!(
            &error.message,
            RepoMessage::NestedConfigUnreadable { path: named, cause }
                if *named == path && cause.contains("denied")
        ),
        "{error:?}"
    );
}

#[test]
fn child_config_files_that_cannot_be_layered_fail_the_state() {
    let fixture = fixture();
    let shared = fixture.child.join(".winter/config.toml");
    fs::write(&shared, "git = 'x'\n").expect("the shared file");
    fs::write(fixture.child.join(".winter/config.local.toml"), "[git]\n").expect("the local file");

    let error = fixture
        .nested(&fixture.env(&[]), |nesting| nesting.state(&fixture.child))
        .expect_err("a refusal");

    assert!(
        matches!(
            &error.message,
            RepoMessage::NestedConfigUnreadable { path, .. } if *path == shared
        ),
        "{error:?}"
    );
    assert!(
        error.to_string().starts_with(&format!(
            "nested workspace config {} cannot be loaded: ",
            shared.display()
        )),
        "{error}"
    );
}

#[test]
fn the_child_is_given_the_chain_and_nothing_of_the_enclosing_workspace() {
    let fixture = fixture();
    let venv = fixture.tree.root().join("venv").display().to_string();
    let pinned_path = fixture
        .tree
        .env()
        .variables()
        .find(|(name, _)| *name == "PATH")
        .and_then(|(_, value)| value.to_str().map(str::to_owned))
        .expect("the pinned PATH");
    let path = format!("{venv}/bin:{pinned_path}");
    let env = fixture.env(&[
        (CHAIN, "/outer"),
        ("WINTER_ENV", "alpha"),
        ("WINTER_WORKSPACE", "/workspace"),
        ("WINTER_LOG_LEVEL", "debug"),
        ("VIRTUAL_ENV", &venv),
        ("PATH", &path),
    ]);

    fixture
        .nested(&env, |nesting| nesting.ensure_verified(&fixture.child))
        .expect("verified");

    let seen = fs::read_to_string(fixture.tree.root().join("calls/winter-env"))
        .expect("the environment of the stand-in");
    let value = |name: &str| {
        seen.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
    };
    let chain = format!("/outer:{}", fixture.own.display());
    assert_eq!(value(CHAIN), Some(chain.as_str()));
    assert_eq!(value("WINTER_ENV"), None);
    assert_eq!(value("WINTER_WORKSPACE"), None);
    assert_eq!(value("VIRTUAL_ENV"), None);
    assert_eq!(value("PATH"), Some(pinned_path.as_str()));
    assert_eq!(value("WINTER_LOG_LEVEL"), Some("debug"));
}

#[test]
fn a_run_verifies_then_starts_the_child_once_with_the_arguments_as_given() {
    let fixture = fixture();
    let env = fixture.env(&[(CHAIN, "/outer"), ("WINTER_ENV", "alpha")]);
    let args = ["env", "destroy", "a b;c", "$HOME"];

    fixture.nested(&env, |nesting| fixture.run(nesting, &args));

    assert_eq!(
        fixture.starts(),
        [
            fixture.status_start(),
            format!("{}|{}", fixture.child.display(), args.join(" ")),
        ]
    );
    let read = |file: &str| {
        fs::read_to_string(fixture.tree.root().join("calls").join(file))
            .expect("what the stand-in noted")
    };
    assert_eq!(read("winter-args"), "[env]\n[destroy]\n[a b;c]\n[$HOME]\n");
    let seen = read("winter-env");
    let chain = format!("{CHAIN}=/outer:{}", fixture.own.display());
    assert!(seen.lines().any(|line| line == chain), "{seen}");
    assert!(
        !seen.lines().any(|line| line.starts_with("WINTER_ENV=")),
        "{seen}"
    );
}

#[test]
fn a_run_delivers_both_streams_in_order_and_answers_how_the_child_ended() {
    let fixture = fixture();
    let env = fixture.env(&[]);
    let output =
        "echo one\necho two >&2\necho\nprintf 'bad \\377 byte\\n'\necho three\nprintf tail >&2\n";

    for (ending, expected) in [("exit 0", 0), ("exit 3", 3), ("kill -KILL $$", -9)] {
        fixture.commands(&format!("{output}{ending}"));

        let (lines, code) = fixture.nested(&env, |nesting| fixture.run(nesting, &["setup"]));

        assert_eq!(
            lines,
            ["one", "two", "", "bad \u{fffd} byte", "three", "tail"],
            "{ending}"
        );
        assert_eq!(code, expected, "{ending}");
    }
}

#[test]
fn a_run_of_a_verified_root_starts_no_second_status_read() {
    let fixture = fixture();
    let env = fixture.env(&[]);

    fixture.nested(&env, |nesting| {
        nesting.ensure_verified(&fixture.child).expect("verified");
        fixture.run(nesting, &["setup"]);
        fixture.run(nesting, &["service", "down", "workspace"]);
    });

    let child = fixture.child.display();
    assert_eq!(
        fixture.starts(),
        [
            fixture.status_start(),
            format!("{child}|setup"),
            format!("{child}|service down workspace"),
        ]
    );
}

#[test]
fn a_run_of_a_root_that_does_not_verify_starts_the_status_read_alone() {
    let fixture = fixture();
    fixture.writes(&document(&fixture.own));

    let error = fixture
        .nested(&fixture.env(&[]), |nesting| {
            nesting.run(&fixture.child, &[OsStr::new("setup")], &mut |line| {
                panic!("no line: {line}")
            })
        })
        .expect_err("a refusal");

    assert_eq!(
        error.message,
        RepoMessage::NestedRootMismatch {
            root: fixture.child.clone(),
            reported: Some(fixture.own.display().to_string()),
        }
    );
    assert_eq!(fixture.starts(), [fixture.status_start()]);
}

#[test]
fn a_run_whose_child_cannot_be_started_names_the_command() {
    let fixture = fixture();
    let env = fixture.env(&[]);

    let error = fixture
        .nested(&env, |nesting| {
            nesting.ensure_verified(&fixture.child).expect("verified");
            // The stand-in stays the file found on the PATH, so that the lookup never reaches a directory of
            // the host; its interpreter is absent, so it cannot start.
            let broken = format!("#!{}\n", fixture.tree.root().join("absent").display());
            fixture
                .tree
                .executable(&fixture.tree.root().join("bin/winter-workspace"), &broken)
                .expect("a stand-in that cannot start");
            let args = ["setup"].map(OsStr::new);
            nesting.run(&fixture.child, &args, &mut |line| panic!("no line: {line}"))
        })
        .expect_err("a failure");

    assert!(
        matches!(
            &error.message,
            RepoMessage::NestedNotStarted { command, root, .. }
                if command == "winter-workspace setup" && *root == fixture.child
        ),
        "{error:?}"
    );
    assert_eq!(error.cwd.as_deref(), Some(fixture.child.as_path()));
}
