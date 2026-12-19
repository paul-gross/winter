//! The architecture rules, applied to this checkout.

use std::path::{Path, PathBuf};
use std::process::Command;

use winter_workspace_dev::architecture::{self, Violation};

/// The directory whose files are the library's sources, from the repository root.
const LIBRARY_SOURCES: &str = "crates/core/src";

/// The directory whose files are the binary's sources, from the repository root.
const BINARY_SOURCES: &str = "crates/cli/src";

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn read(file: &str) -> String {
    let path = repository_root().join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Every file below `directory`, sorted.
fn files_below(directory: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    files
}

fn assert_none(rule: &str, violations: &[Violation]) {
    let lines: Vec<String> = violations
        .iter()
        .map(|violation| format!("  {violation}"))
        .collect();
    assert!(violations.is_empty(), "{rule}:\n{}", lines.join("\n"));
}

#[test]
fn the_package_graph_is_the_one_the_layout_lists() {
    let cargo = std::env::var_os("CARGO").expect("cargo sets CARGO for the tests it runs");
    let output = Command::new(cargo)
        .args([
            "metadata",
            "--no-deps",
            "--locked",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(repository_root())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo metadata failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata =
        cargo_metadata::MetadataCommand::parse(String::from_utf8(output.stdout).unwrap()).unwrap();

    let packages = architecture::workspace_packages(&metadata);

    let mut violations = architecture::member_set(&packages);
    violations.extend(architecture::edges(&packages));
    violations.extend(architecture::unpublished(&packages));
    assert_none("package graph", &violations);
    let executables: Vec<_> = metadata
        .workspace_packages()
        .iter()
        .flat_map(|p| {
            p.targets
                .iter()
                .filter(|t| t.kind.iter().any(|k| k == &cargo_metadata::TargetKind::Bin))
                .map(move |t| (p.name.as_str(), t.name.as_str()))
        })
        .collect();
    assert_eq!(
        executables,
        [
            (architecture::CLI, architecture::CLI),
            (architecture::DEV, "winter-workspace-dev")
        ]
    );
}

#[test]
fn release_manifests_declare_the_static_component() {
    let root = read("Cargo.toml");
    let files = [
        (architecture::CLI, read("crates/cli/Cargo.toml")),
        (architecture::CORE, read("crates/core/Cargo.toml")),
        (architecture::DEV, read("crates/dev/Cargo.toml")),
        (
            architecture::TEST_SUPPORT,
            read("crates/test-support/Cargo.toml"),
        ),
    ];
    let manifests: Vec<_> = files
        .iter()
        .map(|(name, text)| (*name, text.as_str()))
        .collect();
    let component = read("component.toml");
    assert_eq!(
        architecture::release_declaration(&root, &manifests, &component),
        Vec::<String>::new()
    );
}

#[test]
fn the_library_sources_name_nothing_forbidden_and_hold_no_mod_file() {
    let root = repository_root();
    let files = files_below(&root.join(LIBRARY_SOURCES));
    assert!(!files.is_empty(), "{LIBRARY_SOURCES} holds no file");

    let mut violations = Vec::new();
    for path in files {
        let file = path.strip_prefix(&root).unwrap().to_str().unwrap();
        let source = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
        violations.extend(architecture::module_file(file));
        violations.extend(architecture::forbidden_tokens(file, &source));
        violations.extend(architecture::command_file_names(file, &source));
        violations.extend(architecture::topic_file_names(file, &source));
    }

    assert_none("library rules", &violations);
}

#[test]
fn the_binary_sources_start_wait_on_and_signal_no_child() {
    let root = repository_root();
    let files = files_below(&root.join(BINARY_SOURCES));
    assert!(!files.is_empty(), "{BINARY_SOURCES} holds no file");

    let mut violations = Vec::new();
    for path in files {
        let file = path.strip_prefix(&root).unwrap().to_str().unwrap();
        let source = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
        violations.extend(architecture::binary_spawn_tokens(file, &source));
    }

    assert_none("binary rules", &violations);
}

#[test]
fn pushes_run_read_only_gates_notes_and_notices_and_pull_requests_also_the_range() {
    let workflow = read(".github/workflows/check.yml");

    assert_none("workflow", &architecture::workflow(&workflow));
    assert!(!workflow.to_ascii_lowercase().contains("secrets"));
    assert!(workflow.contains("      - run: cargo dev gate full\n      - run: cargo dev notes check\n        if: ${{ !cancelled() }}\n"));
    let envelope: Vec<_> = workflow
        .lines()
        .filter(|line| {
            !line.starts_with("      - run: ")
                && !line.starts_with("      - uses: ")
                && !line.trim_start().starts_with('#')
                && !line.trim().is_empty()
        })
        .collect();
    assert_eq!(
        envelope,
        [
            "name: check",
            "on: [push, pull_request]",
            "permissions:",
            "  contents: read",
            "jobs:",
            "  gate:",
            "    runs-on: ubuntu-24.04",
            "    timeout-minutes: 60",
            "    steps:",
            "        if: ${{ !cancelled() }}",
            "  notices:",
            "    runs-on: ubuntu-24.04",
            "    timeout-minutes: 30",
            "    steps:",
            "        with:",
            "          persist-credentials: false",
            "  notes-owed:",
            "    if: ${{ github.event_name == 'pull_request' }}",
            "    runs-on: ubuntu-24.04",
            "    timeout-minutes: 15",
            "    steps:",
            "        with:",
            "          fetch-depth: 0",
            "          persist-credentials: false",
            "        env:",
            "          BASE: ${{ github.event.pull_request.base.sha }}",
            "          HEAD: ${{ github.event.pull_request.head.sha }}",
            "  dist:",
            "    runs-on: ubuntu-24.04",
            "    timeout-minutes: 60",
            "    steps:",
            "        with:",
            "          persist-credentials: false",
        ]
    );
}

/// The `KEY=value` lines of `dev-tools.env`.
fn pins() -> Vec<(String, String)> {
    read("dev-tools.env")
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

#[test]
fn the_distribution_configuration_matches_the_pin_the_targets_and_the_build_settings() {
    let config: toml::Table = read("dist-workspace.toml").parse().unwrap();
    let dist = config["dist"].as_table().unwrap();
    let pinned = pins()
        .into_iter()
        .find(|(k, _)| k == "CARGO_DIST_VERSION")
        .map(|(_, v)| v);
    assert_eq!(
        dist["cargo-dist-version"].as_str().map(str::to_owned),
        pinned
    );

    let list = |value: &toml::Value| -> Vec<String> {
        let mut names: Vec<String> = value
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    };
    let about: toml::Table = read("about.toml").parse().unwrap();
    assert_eq!(list(&dist["targets"]), list(&about["targets"]));
    assert_eq!(dist["source-tarball"].as_bool(), Some(false));
    // What the release workflow is generated from. `allow-dirty` would let a hand-edited workflow pass.
    assert!(!dist.contains_key("allow-dirty"));
    for (key, value) in [
        ("ci", "github"),
        ("pr-run-mode", "skip"),
        ("github-release", "announce"),
        ("github-attestations-phase", "announce"),
    ] {
        assert_eq!(dist[key].as_str(), Some(value), "{key}");
    }
    for key in ["publish-prereleases", "github-attestations"] {
        assert_eq!(dist[key].as_bool(), Some(true), "{key}");
    }
    for (key, jobs) in [
        ("plan-jobs", &["./release-check-plan"][..]),
        (
            "publish-jobs",
            &["./release-check", "./release-formula", "./release-smoke"],
        ),
        (
            "post-announce-jobs",
            &["./release-body", "./release-verify"],
        ),
    ] {
        assert_eq!(list(&dist[key]), jobs, "{key}");
    }

    for target in list(&dist["targets"]) {
        // The distribution tool, and the launcher that installs the published release.
        for tool in ["CARGO_DIST", "WINTER"] {
            let key = format!("{tool}_SHA256_{}", target.to_uppercase().replace('-', "_"));
            let digest = pins().into_iter().find(|(k, _)| *k == key).map(|(_, v)| v);
            assert!(
                digest.is_some_and(|d| d.len() == 64),
                "dev-tools.env pins no {key}"
            );
        }
    }

    let cargo: toml::Table = read(".cargo/config.toml").parse().unwrap();
    let deployment = cargo["env"]["MACOSX_DEPLOYMENT_TARGET"].as_table().unwrap();
    assert_eq!(deployment["value"].as_str(), Some("15.0"));
    assert_eq!(deployment["force"].as_bool(), Some(true));

    let build = read("crates/cli/build.rs");
    assert_eq!(build.matches("-Wl,-adhoc_codesign").count(), 1);
    assert!(build.contains("if target == \"x86_64-apple-darwin\" {"));
}

#[test]
fn the_cargo_configuration_defines_the_two_aliases() {
    let names = architecture::alias_names(&read(".cargo/config.toml")).unwrap();

    assert_none("aliases", &architecture::aliases(&names));
}

/// The document of the context tree whose fenced blocks hold commands.
const DEVELOPMENT: &str = "context/tooling/development.md";

/// The maintainer procedure whose fenced blocks hold commands.
const RELEASING: &str = "context/tooling/releasing.md";

/// The verifiability matrix.
const MATRIX: &str = "context/verification/matrix.md";

/// Every file of the checkout as its path from the repository root, without the build directory and the
/// repository's own git directory.
fn checkout_files() -> Vec<String> {
    let root = repository_root();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "target" || name == ".git" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            files.extend(files_below(&entry.path()));
        } else {
            files.push(entry.path());
        }
    }
    let mut files: Vec<String> = files
        .iter()
        .map(|path| {
            path.strip_prefix(&root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    files.sort();
    files
}

/// The entry point and the documents of the context tree, each with its text.
fn context_documents() -> Vec<(String, String)> {
    checkout_files()
        .into_iter()
        .filter(|file| architecture::is_context_document(file))
        .map(|file| {
            let text = read(&file);
            (file, text)
        })
        .collect()
}

#[test]
fn the_context_documents_are_reachable_from_the_entry_point_and_their_links_resolve() {
    let files = checkout_files().into_iter().collect();
    let documents = context_documents();
    assert!(documents.len() > 1, "the checkout holds no context tree");

    let mut violations = architecture::reachable(&documents);
    for (file, text) in &documents {
        violations.extend(architecture::links_resolve(file, text, &files));
    }

    assert_none("context tree", &violations);
}

#[test]
fn the_documented_commands_are_gate_commands_or_tests_of_a_workspace_package() {
    let development = architecture::fenced_lines(&read(DEVELOPMENT));
    let matrix = architecture::matrix_commands(&read(MATRIX));
    assert!(!development.is_empty(), "{DEVELOPMENT} holds no command");
    assert!(!matrix.is_empty(), "{MATRIX} holds no command");

    let releasing = architecture::fenced_lines(&read(RELEASING));
    assert!(!releasing.is_empty(), "{RELEASING} holds no command");

    let mut violations = architecture::documented_commands(DEVELOPMENT, &development);
    violations.extend(architecture::documented_commands(RELEASING, &releasing));
    violations.extend(architecture::documented_commands(MATRIX, &matrix));

    assert_none("documented commands", &violations);
}

#[test]
fn the_matrix_declares_its_command_methods_and_its_tools() {
    let matrix = read(MATRIX);

    assert_eq!(
        architecture::matrix_command_ids(&matrix),
        [
            "workspace:unit-test",
            "workspace:unit-test-cli",
            "workspace:unit-test-support",
            "workspace:component-test",
            "workspace:executable-test",
            "workspace:architecture",
            "workspace:notes",
            "workspace:dist-plan",
            "workspace:dist-build",
            "workspace:dist-smoke",
            "workspace:slice-gate",
            "workspace:full-gate",
            "workspace:scenario",
        ]
    );
    assert_eq!(
        architecture::matrix_tool_ids(&matrix),
        ["tool:format", "tool:keep-tree", "tool:bless"]
    );
}

#[test]
fn the_matrix_declares_its_manual_methods_each_with_its_setup_its_success_and_where_it_runs() {
    let methods = architecture::matrix_manual_methods(&read(MATRIX));
    assert!(!methods.is_empty(), "{MATRIX} declares no manual method");

    let ids: Vec<&str> = methods.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "workspace:manual",
            "workspace:manual-interrupt",
            "workspace:manual-dashboard",
            "workspace:manual-tmux",
            "workspace:manual-process-compose",
            "workspace:manual-dist",
            "workspace:manual-gates",
            "workspace:manual-release-preparation",
            "workspace:manual-release-rehearsal",
        ]
    );
    for (id, text) in &methods {
        for stated in ["**Setup.**", "**Success.**"] {
            assert!(text.contains(stated), "{id} does not state {stated}");
        }
        let place = match id.as_str() {
            "workspace:manual" => "fresh directory under the system temporary directory",
            "workspace:manual-gates" | "workspace:manual-release-preparation" => {
                "scratch copy of the checkout in a fresh directory under the system temporary directory"
            }
            "workspace:manual-release-rehearsal" => "public fork with Actions enabled",
            _ => "scratch workspace of `workspace:manual`",
        };
        assert!(
            text.contains(place),
            "{id} does not name where it runs: {place}"
        );
    }
}

#[test]
fn the_readme_has_the_installation_heading_that_the_release_notes_link_to() {
    assert!(
        read("README.md")
            .lines()
            .any(|line| line == "## 🚀 Installation"),
        "README.md lacks the Installation heading the changelog and release notes link to"
    );
}
