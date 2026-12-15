//! `env show` over isolated workspace, Git and provider fixtures.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde_json::json;
use winter_workspace_core::{EnvError, Termination};
use winter_workspace_test_support::{Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

fn show(tree: &TempTree, path: &Path, scope: &str, json: bool) -> Ended {
    let mut arguments = vec!["env", "show", scope];
    if json {
        arguments.push("--json");
    }
    InProcess::new(&arguments)
        .cwd(path)
        .pinned(&tree.env())
        .run()
}

#[test]
fn shows_recorded_layout_and_configured_tracking_without_resolving_or_writing() {
    let tree = TempTree::new().expect("isolated tree");
    let root = WorkspaceBuilder::new(&tree)
        .config(
            r#"
base_port = 5000
ports_per_env = 11
envs_per_workspace = 20
service_prefix = "shared"
env_aliases = ["alpha", "beta"]

[env.workspace.vars]
TOKEN = "literal-fixture-secret"
PASSWORD = { command = "show-lookup" }
UNEXPANDED = "${NOT_DEFINED}"

[[project_repository]]
name = "api"

[[project_repository]]
name = "web"
"#,
        )
        .local_config("service_prefix = 'local'\n")
        .state("[env_index]\nalpha = 5\n")
        .seeded_project("api", &["alpha"])
        .build()
        .expect("workspace")
        .root;
    let worktree = root.join("alpha/api");
    let git = Git::new(&tree).expect("git");
    for (key, value) in [
        ("branch.alpha.remote", "origin"),
        ("branch.alpha.merge", "refs/heads/feature/unfetched"),
    ] {
        git.run(&worktree, &["config", key, value])
            .expect("set fixture tracking");
    }
    let calls = tree.root().join("calls/lookup");
    tree.executable(
        &tree.root().join("bin/show-lookup"),
        &format!(
            "#!/bin/sh\n: > '{}'\nprintf lookup-fixture-secret\n",
            calls.display()
        ),
    )
    .expect("lookup stand-in");
    let before = snapshot(&root);

    // A caller such as a Git hook may point Git at a different checkout.
    let result = InProcess::new(&["env", "show", "alpha", "--json"])
        .cwd(&worktree)
        .pinned(&tree.env())
        .env(
            "GIT_DIR",
            root.join("projects/api/.git")
                .to_str()
                .expect("fixture path"),
        )
        .run();
    assert!(!result.stdout.contains("fixture-secret"));
    assert!(!result.stdout.contains("show-lookup"));
    let document = result.document("feature scope");
    assert_eq!(document["scope"], "alpha");
    assert_eq!(document["kind"], "feature");
    assert_eq!(document["workspace_path"], root.to_string_lossy().as_ref());
    assert_eq!(
        document["path"],
        root.join("alpha").to_string_lossy().as_ref()
    );
    assert_eq!(document["index"], 5);
    assert_eq!(document["port_base"], 5055);
    assert_eq!(document["workspace_port_base"], 5000);
    assert_eq!(document["ports_per_env"], 11);
    assert_eq!(document["envs_per_workspace"], 20);
    assert_eq!(document["service_prefix"], "local");
    assert_eq!(document["worktrees"][0]["branch"], "alpha");
    assert_eq!(
        document["worktrees"][0]["upstream"],
        "origin/feature/unfetched"
    );
    assert_eq!(document["worktrees"][1]["repo"], "web");
    assert_eq!(
        document["worktrees"][1]["unavailable"],
        "no Git checkout at this path"
    );
    assert_eq!(document["runtime"]["providers"], json!([]));
    assert_eq!(
        document["runtime"]["unavailable"],
        "no service provider is configured"
    );

    let human = show(&tree, &root, "workspace", false);
    human.assert_success("workspace scope");
    assert!(human.stdout.contains("Index: 0\n"), "{}", human.stdout);
    assert!(
        human.stdout.contains("Workspace port base: 5000\n"),
        "{}",
        human.stdout
    );
    assert!(human.stdout.contains("origin/main"), "{}", human.stdout);
    assert!(!human.stdout.contains("fixture-secret"));

    let unknown = show(&tree, &root, "beta", true).wrote_nothing(1, "unallocated alias");
    assert!(matches!(
        unknown,
        Termination::Env(error) if matches!(&*error, EnvError::UnknownScope { scope } if scope == "beta")
    ));
    assert_eq!(snapshot(&root), before);
    assert!(!calls.exists());
}

#[test]
fn omits_sensitive_details_of_invalid_configuration() {
    let tree = TempTree::new().expect("isolated tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("[env.workspace.vars]\nTOKEN = 'fixture-secret\n")
        .build()
        .expect("workspace")
        .root;
    let before = snapshot(&root);
    let ending = show(&tree, &root, "workspace", true).wrote_nothing(1, "invalid configuration");
    assert!(matches!(ending, Termination::Config(_)));
    let diagnostic = ending.diagnostic().expect("configuration diagnostic");
    assert!(diagnostic.contains(".winter/config.toml"), "{diagnostic}");
    assert!(!diagnostic.contains("fixture-secret"), "{diagnostic}");
    assert_eq!(snapshot(&root), before);
}

#[test]
fn git_config_cannot_spoof_the_reported_upstream() {
    let tree = TempTree::new().expect("isolated tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("[[project_repository]]\nname = 'api'\n")
        .state("[env_index]\nalpha = 1\n")
        .seeded_project("api", &["alpha"])
        .build()
        .expect("workspace")
        .root;
    let worktree = root.join("alpha/api");
    let git = Git::new(&tree).expect("git");
    for (key, value) in [
        ("branch.alpha.remote", "origin"),
        ("branch.alpha.merge", "refs/heads/actual"),
    ] {
        git.run(&worktree, &["config", key, value])
            .expect("set fixture tracking");
    }
    let spoof = tree.root().join("spoof.gitconfig");
    fs::write(
        &spoof,
        "[branch \"alpha\"]\nremote = false-remote\nmerge = refs/heads/spoofed\n",
    )
    .expect("write unrelated fixture config");
    let before = snapshot(tree.root());
    let document = InProcess::new(&["env", "show", "alpha", "--json"])
        .cwd(&worktree)
        .pinned(&tree.env())
        .env("GIT_CONFIG", spoof.to_str().expect("fixture path"))
        .run()
        .document("tracking with an inherited GIT_CONFIG override");
    assert_eq!(document["worktrees"][0]["upstream"], "origin/actual");
    assert_eq!(snapshot(tree.root()), before);
}

#[test]
fn observes_only_tmux_session_panes_and_processes_and_never_runs_health_probes() {
    let tree = TempTree::new().expect("isolated tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("service_prefix = 'shared'\n")
        .state("[env_index]\nalpha = 1\n")
        .file("alpha/README", b"")
        .file(".winter/config/service-docker/config.toml", b"")
        .file(".winter/config/service-process-compose/config.toml", b"")
        .file(
            ".winter/config/service-tmux/config.toml",
            br#"
[[service]]
name = "api"
target = "0.0"
cmd = "fixture-secret-workload"
port = 4300

health = { type = "cmd", target = "fixture-secret-probe" }
"#,
        )
        .build()
        .expect("workspace")
        .root;
    let socket_dir = tree.root().join("tmp");
    let uid = fs::metadata(&socket_dir).expect("fixture directory").uid();
    let socket = socket_dir.join(format!("tmux-{uid}/winter"));
    let calls = tree.root().join("calls/tmux");
    let process_calls = tree.root().join("calls/pgrep");
    let pane_reply = tree.root().join("panes.tsv");
    let tmux = format!(
        "#!/bin/sh\n\
         [ \"$1|$2|$3\" = '-N|-S|{socket}' ] || exit 3\n\
         printf '%s\\n' \"$4\" >> '{calls}'\n\
         case \"$4\" in\n\
         list-sessions) printf 'shared-alpha\\t$7\\t%s\\talpha\\t789\\n' '{root}' ;;\n\
         list-panes)\n\
             [ \"$5|$6|$7\" = '-s|-t|$7' ] || exit 5\n\
             while IFS= read -r row; do printf '%s\\n' \"$row\"; done < '{pane_reply}' ;;\n\
         *) exit 4 ;;\n\
         esac\n\
         printf 'fixture-secret-stderr\\n' >&2\n",
        socket = socket.display(),
        calls = calls.display(),
        root = root.display(),
        pane_reply = pane_reply.display(),
    );
    tree.executable(&tree.root().join("bin/tmux"), &tmux)
        .expect("tmux stand-in");
    tree.executable(
        &tree.root().join("bin/pgrep"),
        &format!("#!/bin/sh\nprintf '%s\\n' \"$2\" >> '{}'\n[ \"$1|$2\" = '-P|12345' ] || exit 3\nprintf '12346\\n'\n", process_calls.display()),
    )
    .expect("pgrep stand-in");
    for provider in ["docker", "process-compose"] {
        let path = tree.root().join("calls").join(provider);
        tree.executable(
            &tree.root().join("bin").join(provider),
            &format!("#!/bin/sh\n: > '{}'\nexit 8\n", path.display()),
        )
        .expect("unavailable provider stand-in");
    }
    let before = snapshot(&root);
    let inspect = || {
        InProcess::new(&["env", "show", "alpha", "--json"])
            .cwd(&root)
            .pinned(&tree.env())
            .env("TMUX_TMPDIR", socket_dir.to_str().expect("fixture path"))
            .run()
    };
    let missing = inspect().document("no existing tmux socket");
    assert_eq!(
        missing["runtime"]["providers"][2]["unavailable"],
        "no existing Winter tmux socket was found",
    );
    assert!(!calls.exists());
    let socket_parent = socket.parent().expect("socket parent");
    assert!(!socket_parent.exists());
    fs::create_dir(socket_parent).expect("fixture directory");
    fs::write(&socket, "").expect("stand-in socket marker");
    let owned = format!(
        "shared-alpha\t$7\t{}\talpha\t789\t0.0\t12345\n",
        root.display()
    );
    fs::write(&pane_reply, &owned).expect("owned pane reply");
    let result = inspect();
    assert!(!result.stdout.contains("fixture-secret"));
    let document = result.document("only safe provider observations");
    let providers = &document["runtime"]["providers"];
    assert!(providers[0]["unavailable"].is_string(), "{providers}");
    assert!(providers[1]["unavailable"].is_string(), "{providers}");
    assert_eq!(
        providers[2],
        json!({
            "provider": "tmux",
            "services": [{"name": "api", "state": "running", "health": "unknown", "ports": [4300]}],
            "unavailable": null,
        }),
    );
    assert_eq!(
        fs::read_to_string(&calls).expect("tmux calls"),
        "list-sessions\nlist-panes\n"
    );
    for reply in [
        String::new(),
        "shared-alpha\t$8\t\t\t789\t0.0\t54321\n".to_owned(),
        "shared-alpha\t$7\t\t\t789\t0.0\t54321\n".to_owned(),
        format!("renamed\t$7\t{}\talpha\t789\t0.0\t54321\n", root.display()),
        format!(
            "shared-alpha\t$7\t{}\talpha\t999\t0.0\t54321\n",
            root.display()
        ),
        format!("{owned}shared-alpha\t$7\t/other-workspace\talpha\t789\t0.1\t54321\n"),
    ] {
        fs::write(&pane_reply, reply).expect("changed session pane reply");
        let changed = inspect().document("changed tmux session");
        let tmux = &changed["runtime"]["providers"][2];
        assert_eq!(tmux["services"], json!([]));
        assert_eq!(
            tmux["unavailable"],
            "could not verify tmux session ownership with its panes",
        );
    }
    assert_eq!(
        fs::read_to_string(process_calls).expect("pgrep calls"),
        "12345\n"
    );
    for provider in ["docker", "process-compose"] {
        assert!(!tree.root().join("calls").join(provider).exists());
    }
    assert_eq!(snapshot(&root), before);
}
