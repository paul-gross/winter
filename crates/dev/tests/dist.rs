//! `cargo dev dist check` and `cargo dev dist build`, run against stand-in tools in a scratch checkout: no
//! network, no real `cargo-dist`, and nothing written outside a scratch directory.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use winter_workspace_dev::dist;

const DEADLINE: Duration = Duration::from_secs(60);
const TARGET: &str = "x86_64-unknown-linux-musl";
const DIGEST: &str = "ab";
const WORKFLOW: &str = ".github/workflows/release.yml";
/// What the stand-in generates as the release workflow.
const GENERATED: &str = "generated";
const MEMBERS: [&str; 5] = [
    "CHANGELOG.md",
    "LICENSE",
    "README.md",
    "THIRD-PARTY-NOTICES.md",
    "component.toml",
];

/// A plan listing the expected assets of a release, with `@PRE@` standing for the prerelease flag. `extra` is
/// spliced in as one more artifact when it is not empty.
fn plan(extra: &str) -> String {
    let members = [
        "CHANGELOG.md",
        "LICENSE",
        "README.md",
        "THIRD-PARTY-NOTICES.md",
        "component.toml",
        "winter-workspace",
    ]
    .map(|n| format!("{{\"name\":\"{n}\"}}"))
    .join(",");
    let mut artifacts: Vec<String> = dist::TARGETS
        .iter()
        .flat_map(|t| {
            [
                format!("\"winter-workspace-{t}.tar.xz\":{{\"kind\":\"executable-zip\",\"assets\":[{members}]}}"),
                format!("\"winter-workspace-{t}.tar.xz.sha256\":{{\"kind\":\"checksum\"}}"),
            ]
        })
        .collect();
    artifacts.push("\"sha256.sum\":{\"kind\":\"unified-checksum\"}".to_owned());
    artifacts.push("\"winter-workspace.rb\":{\"kind\":\"installer\"}".to_owned());
    if !extra.is_empty() {
        artifacts.push(format!("\"{extra}\":{{\"kind\":\"source-tarball\"}}"));
    }
    format!(
        "{{\"announcement_is_prerelease\":@PRE@,\"publish_prereleases\":true,\"releases\":[{{\"app_name\":\"winter-workspace\"}}],\"artifacts\":{{{}}}}}",
        artifacts.join(",")
    )
}

fn executable(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Checkout {
    scratch: tempfile::TempDir,
    root: PathBuf,
}

/// A checkout with the manifests the plan copies and a stand-in `dist` that answers `plan` with `plan.json`
/// and `build` with an archive of the committed files whose `LICENSE` is `archived_license`.
fn checkout(plan: &str, archived_license: &str) -> Checkout {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("repo");
    fs::create_dir_all(root.join("crates/app/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/app\"]\n\n[workspace.package]\nversion = \"1.2.3\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion.workspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/app/src/main.rs"),
        "fn main() { real() }\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), "# lock\n").unwrap();
    fs::write(root.join("dist-workspace.toml"), "[dist]\n").unwrap();
    for name in MEMBERS {
        fs::write(root.join(name), format!("committed {name}")).unwrap();
    }
    fs::write(
        root.join("dev-tools.env"),
        format!("CARGO_DIST_SHA256_X86_64_UNKNOWN_LINUX_MUSL={DIGEST}\n"),
    )
    .unwrap();
    fs::write(root.join(".tools-plan.json"), plan).unwrap();
    fs::create_dir_all(root.join(".github/workflows")).unwrap();
    fs::write(root.join(WORKFLOW), GENERATED).unwrap();

    let archive = format!("winter-workspace-{TARGET}");
    let script = format!(
        r#"#!/bin/sh
echo "$*" >> "{calls}"
case "$1" in
generate)
	[ "$2" = --check ] || exit 2
	[ "$(cat {WORKFLOW})" = {GENERATED} ] || {{ echo 'release.yml has out of date contents' >&2; exit 1; }}
	;;
host)
	[ -f "{accepts}" ] && exit 0
	for f in target/distrib/*-dist-manifest.json; do
		case "$(cat "$f")" in '{{'*) ;; *) echo 'failed to parse JSON' >&2; exit 255 ;; esac
	done
	;;
plan)
	case "$3" in *-rc.*) pre=true ;; *) pre=false ;; esac
	sed "s/@PRE@/$pre/" "{plan}"
	;;
build)
	d=target/distrib
	mkdir -p "$d" "{stage}/{archive}"
	for f in {members}; do cp "$f" "{stage}/{archive}/$f"; done
	printf '%s' '{license}' > "{stage}/{archive}/LICENSE"
	printf 'binary' > "{stage}/{archive}/winter-workspace"
	chmod 755 "{stage}/{archive}/winter-workspace"
	tar -cf "$d/{archive}.tar.xz" -C "{stage}" "{archive}"
	: > "$d/{archive}.tar.xz.sha256"; : > "$d/sha256.sum"; : > "$d/winter-workspace.rb"
	echo '{{}}'
	;;
esac
"#,
        calls = scratch.path().join("calls").display(),
        accepts = scratch.path().join("host-accepts-anything").display(),
        plan = root.join(".tools-plan.json").display(),
        stage = scratch.path().join("stage").display(),
        members = MEMBERS.join(" "),
        license = archived_license,
    );
    executable(&root.join(".tools/bin/dist"), &script);
    fs::write(root.join(".tools/bin/dist.sha256"), format!("{DIGEST}\n")).unwrap();
    Checkout { scratch, root }
}

fn run_check(checkout: &Checkout) -> Vec<String> {
    dist::check(&checkout.root, DEADLINE, &mut Vec::new())
}

fn run_build(checkout: &Checkout, env: &dyn Fn(&str) -> Option<OsString>) -> Vec<String> {
    dist::build(&checkout.root, TARGET, env, DEADLINE, &mut Vec::new())
}

fn with_compiler(name: &str) -> Option<OsString> {
    (name == "CC_x86_64_unknown_linux_musl").then(|| "cc".into())
}

#[test]
fn a_plan_of_the_expected_assets_passes_for_the_candidate_and_the_stable_version() {
    let checkout = checkout(&plan(""), "committed LICENSE");
    let manifest = fs::read(checkout.root.join("Cargo.toml")).unwrap();

    assert_eq!(run_check(&checkout), Vec::<String>::new());

    assert_eq!(
        fs::read(checkout.root.join("Cargo.toml")).unwrap(),
        manifest
    );
}

/// Each tool call of a check, in order.
fn calls(checkout: &Checkout) -> Vec<String> {
    fs::read_to_string(checkout.scratch.path().join("calls"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_check_compares_the_workflow_and_plans_the_exact_version_to_tag() {
    let checkout = checkout(&plan(""), "committed LICENSE");
    let manifest = fs::read_to_string(checkout.root.join("Cargo.toml")).unwrap();
    fs::write(
        checkout.root.join("Cargo.toml"),
        manifest.replace("1.2.3", "1.2.3-rc.7"),
    )
    .unwrap();

    assert_eq!(run_check(&checkout), Vec::<String>::new());

    let host = "host --tag v1.2.3-rc.7 --steps=upload --steps=release --output-format=json";
    let planned = |tag: &str| format!("plan --tag {tag} --output-format=json");
    assert_eq!(
        calls(&checkout),
        [
            "generate --check".to_owned(),
            planned("v1.2.3"),
            planned("v1.2.3-rc.1"),
            planned("v1.2.3-rc.7"),
            host.to_owned(),
            host.to_owned(),
        ]
    );
}

#[test]
fn a_release_workflow_that_drifted_fails_the_check_and_is_left_alone() {
    let checkout = checkout(&plan(""), "committed LICENSE");
    fs::write(checkout.root.join(WORKFLOW), "edited").unwrap();

    let faults = run_check(&checkout);

    assert_eq!(faults.len(), 1, "{faults:?}");
    assert!(
        faults[0].contains(WORKFLOW) && faults[0].contains("out of date"),
        "{faults:?}"
    );
    assert_eq!(
        fs::read_to_string(checkout.root.join(WORKFLOW)).unwrap(),
        "edited"
    );
}

/// The workflow is regenerated, so it has not drifted: the plan alone must refuse the revision.
#[test]
fn disabled_prerelease_publishing_fails_the_check_of_an_undrifted_workflow() {
    let disabled = plan("").replace(
        "\"publish_prereleases\":true",
        "\"publish_prereleases\":false",
    );
    let checkout = checkout(&disabled, "committed LICENSE");

    let faults = run_check(&checkout);

    assert_eq!(faults.len(), 2, "{faults:?}");
    assert!(
        faults
            .iter()
            .all(|f| f.contains("publish_prereleases false")),
        "{faults:?}"
    );
}

#[test]
fn a_tool_whose_host_step_accepts_a_failed_plan_check_fails_the_check() {
    let checkout = checkout(&plan(""), "committed LICENSE");
    fs::write(checkout.scratch.path().join("host-accepts-anything"), "").unwrap();

    let faults = run_check(&checkout);

    assert_eq!(faults.len(), 1, "{faults:?}");
    assert!(faults[0].contains(dist::PLAN_MARKER), "{faults:?}");
}

#[test]
fn a_source_asset_in_the_plan_fails_the_check() {
    let checkout = checkout(&plan("source.tar.gz"), "committed LICENSE");

    let faults = run_check(&checkout);

    assert_eq!(faults.len(), 2, "{faults:?}");
    assert!(
        faults
            .iter()
            .all(|f| f.contains("extra asset source.tar.gz"))
    );
}

#[test]
fn a_missing_or_unpinned_tool_fails_the_check_and_points_to_the_bootstrap() {
    let checkout = checkout(&plan(""), "committed LICENSE");
    fs::write(checkout.root.join(".tools/bin/dist.sha256"), "cd\n").unwrap();
    let faults = run_check(&checkout);
    assert!(faults[0].contains("not the version") && faults[0].contains("bootstrap-tools.sh"));

    fs::remove_file(checkout.root.join(".tools/bin/dist")).unwrap();
    let faults = run_check(&checkout);
    assert!(faults[0].contains("not installed") && faults[0].contains("bootstrap-tools.sh"));
}

#[test]
fn a_native_build_of_the_committed_files_passes_and_leaves_its_assets() {
    let checkout = checkout(&plan(""), "committed LICENSE");

    let faults = run_build(&checkout, &with_compiler);

    assert_eq!(faults, Vec::<String>::new());
    let distrib = checkout.root.join("target/distrib");
    for name in [
        &format!("winter-workspace-{TARGET}.tar.xz"),
        &format!("winter-workspace-{TARGET}.tar.xz.sha256"),
        "sha256.sum",
        "winter-workspace.rb",
        "dist-manifest.json",
    ] {
        assert!(distrib.join(name).is_file(), "{name}");
    }
}

#[test]
fn an_archive_whose_file_differs_from_the_committed_one_fails_the_build() {
    let checkout = checkout(&plan(""), "tampered");

    let faults = run_build(&checkout, &with_compiler);

    assert_eq!(faults.len(), 1, "{faults:?}");
    assert!(faults[0].contains("LICENSE differs from the committed file"));
}

#[test]
fn a_linux_build_without_its_c_compiler_fails_before_the_tool_runs() {
    let checkout = checkout(&plan(""), "committed LICENSE");

    let faults = run_build(&checkout, &|_| None);

    assert_eq!(faults.len(), 1);
    assert!(faults[0].contains("musl-gcc"));
    assert!(!checkout.root.join("target").exists());
}
