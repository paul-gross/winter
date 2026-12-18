//! `THIRD-PARTY-NOTICES.md`: the licenses of the crates compiled into the production `winter-workspace`.
//!
//! The pinned `cargo-about`, which `scripts/bootstrap-tools.sh` installs under `.tools/bin`, reads the locked
//! default-feature graph of the binary's package under the checkout's `about.toml` and renders it through
//! `about.hbs`, offline. [`write`] is the one writer of the file. [`check`] first renders a dependency fixture
//! through the same configuration, so a renderer or configuration that lists the wrong crates fails even when
//! the committed file is fresh, then renders the checkout outside it and compares.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::step::{self, Outcome, Step};

/// The generated file, under the repository root.
pub const FILE: &str = "THIRD-PARTY-NOTICES.md";

/// The pinned renderer, under the repository root.
pub const TOOL: &str = ".tools/bin/cargo-about";

/// The file of tool pins, under the repository root.
pub const PINS: &str = "dev-tools.env";

/// What the bootstrap records beside the tool: the digest of the archive it was verified from.
const TOOL_DIGEST: &str = ".tools/bin/cargo-about.sha256";

/// The configuration and template the renderer reads, under the repository root.
const CONFIG: &str = "about.toml";
const TEMPLATE: &str = "about.hbs";

/// The manifest of the binary's package, under the repository root.
const MANIFEST: &str = "crates/cli/Cargo.toml";

const BOOTSTRAP: &str = "run ./scripts/bootstrap-tools.sh";
const RERUN: &str = "run cargo dev notices";

/// The crates of the dependency fixture. Only [`TARGET_ONLY`], a production dependency on release targets
/// alone, belongs in its notices.
pub const TARGET_ONLY: &str = "notices-fixture-target-only";
pub const PRIVATE_MEMBER: &str = "notices-fixture-private";
pub const TEST_ONLY: &str = "notices-fixture-test-only";

/// The step that renders the graph of `manifest` with the configuration and template under `root` into `out`.
pub fn render_step(tool: &Path, root: &Path, manifest: &Path, out: &Path) -> Step {
    let mut args: Vec<OsString> = ["generate", "--frozen", "--fail", "--manifest-path"]
        .map(OsString::from)
        .into();
    args.push(manifest.into());
    args.push("--config".into());
    args.push(root.join(CONFIG).into());
    args.push("--output-file".into());
    args.push(out.into());
    args.push(root.join(TEMPLATE).into());
    Step {
        name: "cargo-about",
        program: tool.to_path_buf(),
        args,
    }
}

/// The installed renderer, once its recorded archive digest is one `dev-tools.env` pins.
fn tool(root: &Path) -> Result<PathBuf, String> {
    pinned_tool(root, TOOL, TOOL_DIGEST, "CARGO_ABOUT_SHA256_")
}

/// The tool installed at `tool` under `root`, once the digest recorded in `digest_file` is one of the
/// `dev-tools.env` pins whose key starts with `pin_prefix`. The rule that tells the pinned tool from a stale one.
pub(crate) fn pinned_tool(
    root: &Path,
    tool: &str,
    digest_file: &str,
    pin_prefix: &str,
) -> Result<PathBuf, String> {
    let path = root.join(tool);
    if !path.is_file() {
        return Err(format!("{tool} is not installed; {BOOTSTRAP}"));
    }
    let pins =
        fs::read_to_string(root.join(PINS)).map_err(|e| format!("cannot read {PINS}: {e}"))?;
    let recorded = fs::read_to_string(root.join(digest_file)).unwrap_or_default();
    let pinned = pins.lines().any(|line| {
        line.split_once('=')
            .is_some_and(|(key, digest)| key.starts_with(pin_prefix) && digest == recorded.trim())
    });
    if !pinned {
        return Err(format!(
            "{tool} is not the version {PINS} pins; {BOOTSTRAP}"
        ));
    }
    Ok(path)
}

/// Runs `step`, failing with a line that names `what` unless it passes.
fn run(step: &Step, what: &str, deadline: Duration, err: &mut dyn Write) -> Result<(), String> {
    match step::run_step(step, deadline, err) {
        Outcome::Passed => Ok(()),
        Outcome::Failed => Err(format!("{} failed on {what}", step.name)),
        Outcome::Interrupted => Err("interrupted".to_owned()),
    }
}

/// Renders the graph of `manifest` with the configuration under `root`, in a scratch directory.
fn render(
    tool: &Path,
    root: &Path,
    manifest: &Path,
    what: &str,
    deadline: Duration,
    err: &mut dyn Write,
) -> Result<Vec<u8>, String> {
    let scratch =
        tempfile::tempdir().map_err(|e| format!("cannot create a scratch directory: {e}"))?;
    let out = scratch.path().join(FILE);
    run(
        &render_step(tool, root, manifest, &out),
        what,
        deadline,
        err,
    )?;
    fs::read(&out).map_err(|e| format!("cargo-about wrote no output for {what}: {e}"))
}

/// `cargo dev notices`: renders the checkout's notices and replaces the committed file with them. A failed
/// render leaves the file as it was.
pub fn write(root: &Path, deadline: Duration, err: &mut dyn Write) -> Result<(), String> {
    let tool = tool(root)?;
    let notices = render(
        &tool,
        root,
        &root.join(MANIFEST),
        "the checkout",
        deadline,
        err,
    )?;
    fs::write(root.join(FILE), notices).map_err(|e| format!("cannot write {FILE}: {e}"))
}

/// `cargo dev notices check`: the [fixture check](fixture) and the [freshness check](fresh), each run whatever
/// the other answers. Answers every failure; the checkout is never changed.
pub fn check(cargo: &Path, root: &Path, deadline: Duration, err: &mut dyn Write) -> Vec<String> {
    let tool = match tool(root) {
        Ok(tool) => tool,
        Err(e) => return vec![e],
    };
    [
        fixture(&tool, cargo, root, deadline, err),
        fresh(&tool, root, deadline, err),
    ]
    .into_iter()
    .filter_map(Result::err)
    .collect()
}

/// The committed file is what the renderer writes for the checkout now.
pub fn fresh(
    tool: &Path,
    root: &Path,
    deadline: Duration,
    err: &mut dyn Write,
) -> Result<(), String> {
    let expected = render(
        tool,
        root,
        &root.join(MANIFEST),
        "the checkout",
        deadline,
        err,
    )?;
    match fs::read(root.join(FILE)) {
        Ok(found) if found == expected => Ok(()),
        Ok(_) => Err(format!("{FILE} is out of date; {RERUN}")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(format!("{FILE} is missing; {RERUN}")),
        Err(e) => Err(format!("cannot read {FILE}: {e}")),
    }
}

/// The renderer, under the checkout's configuration and template, lists exactly the production crates of a
/// locked fixture graph: a dependency used only on release targets other than a typical host's, and not a
/// private workspace member or a test-only dependency. Two renders of the same lockfile are identical.
pub fn fixture(
    tool: &Path,
    cargo: &Path,
    root: &Path,
    deadline: Duration,
    err: &mut dyn Write,
) -> Result<(), String> {
    let scratch =
        tempfile::tempdir().map_err(|e| format!("cannot create a scratch directory: {e}"))?;
    let fixture = scratch.path();
    write_fixture(root, fixture).map_err(|e| format!("cannot write the notices fixture: {e}"))?;
    let manifest = fixture.join(MANIFEST);
    let lock = Step {
        name: "cargo generate-lockfile",
        program: cargo.to_path_buf(),
        args: ["generate-lockfile", "--offline", "--manifest-path"]
            .map(OsString::from)
            .into_iter()
            .chain([manifest.clone().into()])
            .collect(),
    };
    run(&lock, "the notices fixture", deadline, err)?;

    let first = render(
        tool,
        fixture,
        &manifest,
        "the notices fixture",
        deadline,
        err,
    )?;
    let second = render(
        tool,
        fixture,
        &manifest,
        "the notices fixture",
        deadline,
        err,
    )?;
    if first != second {
        return Err("two renders of the notices fixture's lockfile differ".to_owned());
    }
    let notices = String::from_utf8_lossy(&first);
    let listed = |name: &str| notices.contains(&format!("- {name} 1.0.0\n"));
    let mut wrong = Vec::new();
    if !listed(TARGET_ONLY) {
        wrong.push(format!(
            "omits the target-specific production dependency {TARGET_ONLY}"
        ));
    }
    for (name, kind) in [
        (PRIVATE_MEMBER, "private member"),
        (TEST_ONLY, "test-only dependency"),
    ] {
        if notices.contains(name) {
            wrong.push(format!("lists the {kind} {name}"));
        }
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the notices fixture's rendering {}",
            wrong.join(", ")
        ))
    }
}

/// The MIT license text the fixture's third-party crates carry.
const MIT: &str = r#"Copyright (c) 2026 Notices Fixture

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"#;

/// Writes the fixture workspace under `fixture`: the binary's package where the checkout keeps it, with the
/// checkout's configuration and template, a private member it depends on, and two third-party path crates,
/// one a dependency on musl targets only and one a dev-dependency.
fn write_fixture(root: &Path, fixture: &Path) -> io::Result<()> {
    for file in [CONFIG, TEMPLATE] {
        fs::copy(root.join(file), fixture.join(file))?;
    }
    let file = |path: &str, text: &str| -> io::Result<()> {
        let path = fixture.join(path);
        fs::create_dir_all(path.parent().unwrap_or(fixture))?;
        fs::write(path, text)
    };
    let package = |name: &str, license: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\
             license = \"{license}\"\n"
        )
    };
    file(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/cli\", \"crates/private\"]\nexclude = [\"vendor\"]\nresolver = \"3\"\n",
    )?;
    file(
        MANIFEST,
        &format!(
            "{}publish = false\n\n[dependencies]\n{PRIVATE_MEMBER} = {{ path = \"../private\" }}\n\n\
             [target.'cfg(all(target_os = \"linux\", target_env = \"musl\"))'.dependencies]\n\
             {TARGET_ONLY} = {{ path = \"../../vendor/target-only\" }}\n\n\
             [dev-dependencies]\n{TEST_ONLY} = {{ path = \"../../vendor/test-only\" }}\n",
            package("winter-workspace", "FSL-1.1-ALv2")
        ),
    )?;
    file("crates/cli/src/main.rs", "fn main() {}\n")?;
    file(
        "crates/private/Cargo.toml",
        &format!(
            "{}publish = false\n",
            package(PRIVATE_MEMBER, "FSL-1.1-ALv2")
        ),
    )?;
    file("crates/private/src/lib.rs", "")?;
    for (directory, name) in [("target-only", TARGET_ONLY), ("test-only", TEST_ONLY)] {
        file(
            &format!("vendor/{directory}/Cargo.toml"),
            &package(name, "MIT"),
        )?;
        file(&format!("vendor/{directory}/src/lib.rs"), "")?;
        file(&format!("vendor/{directory}/LICENSE"), MIT)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use winter_workspace_test_support::TempTree;

    const DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    /// An isolated checkout with the pins, the configuration, and a stand-in renderer recorded as
    /// bootstrapped. The stand-in runs `script` with the renderer's arguments; `$out` is its output file.
    fn checkout(script: &str) -> (TempTree, PathBuf) {
        let tree = TempTree::new().unwrap();
        let root = tree.workspace_dir();
        fs::write(
            root.join(PINS),
            format!("CARGO_ABOUT_VERSION=0.8.4\nCARGO_ABOUT_SHA256_X={DIGEST}\n"),
        )
        .unwrap();
        fs::write(root.join(CONFIG), "").unwrap();
        fs::write(root.join(TEMPLATE), "").unwrap();
        // Only the helper's copy process opens the executable for writing. A concurrent
        // fork in another test cannot inherit a writer and cause ETXTBSY at launch.
        tree.executable(
            &root.join(TOOL),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"${{0%/*}}/calls\"\n\
                 while [ \"$1\" != --output-file ]; do shift; done; out=\"$2\"\n{script}\n"
            ),
        )
        .unwrap();
        fs::write(root.join(TOOL_DIGEST), format!("{DIGEST}\n")).unwrap();
        (tree, root)
    }

    const DEADLINE: Duration = Duration::from_secs(60);

    #[test]
    fn the_render_step_runs_the_pinned_renderer_offline_on_the_given_graph() {
        let step = render_step(
            Path::new("/r/.tools/bin/cargo-about"),
            Path::new("/r"),
            Path::new("/r/crates/cli/Cargo.toml"),
            Path::new("/s/out.md"),
        );
        let args: Vec<_> = step.args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(step.program, Path::new("/r/.tools/bin/cargo-about"));
        assert_eq!(
            args,
            [
                "generate",
                "--frozen",
                "--fail",
                "--manifest-path",
                "/r/crates/cli/Cargo.toml",
                "--config",
                "/r/about.toml",
                "--output-file",
                "/s/out.md",
                "/r/about.hbs"
            ]
        );
    }

    #[test]
    fn writing_replaces_the_file_with_the_rendering_and_repeats_unchanged() {
        let (_tree, root) = checkout("printf 'rendered\\n' > \"$out\"");
        fs::write(root.join(FILE), "old\n").unwrap();

        write(&root, DEADLINE, &mut std::io::stderr()).unwrap();
        assert_eq!(fs::read_to_string(root.join(FILE)).unwrap(), "rendered\n");
        write(&root, DEADLINE, &mut std::io::stderr()).unwrap();
        assert_eq!(fs::read_to_string(root.join(FILE)).unwrap(), "rendered\n");
        let calls = fs::read_to_string(root.join(".tools/bin/calls")).unwrap();
        assert!(
            calls.contains(&format!("{}\n", root.join(MANIFEST).display())),
            "{calls}"
        );
    }

    #[test]
    fn a_failed_render_fails_and_leaves_the_file_as_it_was() {
        let (_tree, root) = checkout("printf 'partial\\n' > \"$out\"; exit 1");
        fs::write(root.join(FILE), "old\n").unwrap();

        let e = write(&root, DEADLINE, &mut std::io::stderr()).unwrap_err();
        assert!(e.contains("cargo-about failed"), "{e}");
        assert_eq!(fs::read_to_string(root.join(FILE)).unwrap(), "old\n");
        let e = fresh(&root.join(TOOL), &root, DEADLINE, &mut std::io::stderr()).unwrap_err();
        assert!(e.contains("cargo-about failed"), "{e}");
    }

    #[test]
    fn the_freshness_check_rejects_stale_and_missing_output_and_writes_nothing() {
        let (_tree, root) = checkout("printf 'rendered\\n' > \"$out\"");
        let tool = root.join(TOOL);

        let e = fresh(&tool, &root, DEADLINE, &mut std::io::stderr()).unwrap_err();
        assert_eq!(e, format!("{FILE} is missing; {RERUN}"));
        assert!(!root.join(FILE).exists());

        fs::write(root.join(FILE), "stale\n").unwrap();
        let e = fresh(&tool, &root, DEADLINE, &mut std::io::stderr()).unwrap_err();
        assert_eq!(e, format!("{FILE} is out of date; {RERUN}"));
        assert_eq!(fs::read_to_string(root.join(FILE)).unwrap(), "stale\n");

        fs::write(root.join(FILE), "rendered\n").unwrap();
        fresh(&tool, &root, DEADLINE, &mut std::io::stderr()).unwrap();
    }

    #[test]
    fn a_missing_or_unpinned_renderer_is_refused_before_it_runs() {
        let (_tree, root) = checkout("printf 'rendered\\n' > \"$out\"");
        fs::write(root.join(TOOL_DIGEST), "f".repeat(64)).unwrap();

        let e = write(&root, DEADLINE, &mut std::io::stderr()).unwrap_err();
        assert!(
            e.contains("not the version") && e.contains(BOOTSTRAP),
            "{e}"
        );
        assert!(!root.join(".tools/bin/calls").exists());

        fs::remove_file(root.join(TOOL)).unwrap();
        let errors = check(
            Path::new("/bin/true"),
            &root,
            DEADLINE,
            &mut std::io::stderr(),
        );
        assert_eq!(errors, [format!("{TOOL} is not installed; {BOOTSTRAP}")]);
    }

    #[test]
    fn the_fixture_check_requires_exactly_the_target_specific_production_dependency() {
        let cases = [
            (format!("- {TARGET_ONLY} 1.0.0"), None),
            (String::new(), Some("omits the target-specific")),
            (
                format!("- {TARGET_ONLY} 1.0.0\n- {PRIVATE_MEMBER} 1.0.0"),
                Some("lists the private member"),
            ),
            (
                format!("- {TARGET_ONLY} 1.0.0\n- {TEST_ONLY} 1.0.0"),
                Some("lists the test-only dependency"),
            ),
        ];
        for (listing, expected) in cases {
            let (_tree, root) = checkout(&format!("printf -- '{listing}\\n' > \"$out\""));

            let result = fixture(
                &root.join(TOOL),
                Path::new("/bin/true"),
                &root,
                DEADLINE,
                &mut std::io::stderr(),
            );

            match expected {
                None => result.unwrap(),
                Some(expected) => {
                    let e = result.unwrap_err();
                    assert!(e.contains(expected), "{e}");
                }
            }
            let calls = fs::read_to_string(root.join(".tools/bin/calls")).unwrap();
            assert!(
                !calls.contains(&root.join(MANIFEST).display().to_string()),
                "{calls}"
            );
        }
    }

    #[test]
    fn the_fixture_check_rejects_renders_that_differ() {
        let (_tree, root) = checkout(&format!(
            "printf -- '- {TARGET_ONLY} 1.0.0\\n%s\\n' $$ > \"$out\""
        ));

        let e = fixture(
            &root.join(TOOL),
            Path::new("/bin/true"),
            &root,
            DEADLINE,
            &mut std::io::stderr(),
        )
        .unwrap_err();

        assert!(e.contains("differ"), "{e}");
    }

    #[test]
    fn a_failed_fixture_lock_or_render_fails_the_fixture_check() {
        let (_tree, root) = checkout("printf 'x\\n' > \"$out\"");
        let e = fixture(
            &root.join(TOOL),
            Path::new("/bin/false"),
            &root,
            DEADLINE,
            &mut std::io::stderr(),
        )
        .unwrap_err();
        assert!(e.contains("cargo generate-lockfile failed"), "{e}");

        let (_tree, root) = checkout("exit 1");
        let e = fixture(
            &root.join(TOOL),
            Path::new("/bin/true"),
            &root,
            DEADLINE,
            &mut std::io::stderr(),
        )
        .unwrap_err();
        assert!(
            e.contains("cargo-about failed on the notices fixture"),
            "{e}"
        );
    }

    #[test]
    fn the_check_reports_a_bad_fixture_even_when_the_file_is_fresh() {
        let (_tree, root) = checkout("printf 'rendered\\n' > \"$out\"");
        fs::write(root.join(FILE), "rendered\n").unwrap();

        let errors = check(
            Path::new("/bin/true"),
            &root,
            DEADLINE,
            &mut std::io::stderr(),
        );

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("omits the target-specific"),
            "{errors:?}"
        );
    }
}
