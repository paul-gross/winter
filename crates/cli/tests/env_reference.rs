//! Text streams from the recorded environment scenarios, which replay does not compare.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use winter_workspace_test_support::{
    Exit,
    scenario::{Scenario, compare::parse_exit, fixture, runner::run_rust_steps},
};

const SCENARIOS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scenarios/env");
const BINARY: &str = env!("CARGO_BIN_EXE_winter-workspace");

/// Read an expectation if present; only a missing file permits falling back to the record.
fn stream(scenario: &Scenario, step: usize, name: &str) -> Vec<u8> {
    let relative = format!("steps/{step:02}/{name}");
    let expected = scenario.dir.join("expected").join(&relative);
    match std::fs::read(&expected) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let recorded = scenario.dir.join("record").join(relative);
            std::fs::read(&recorded)
                .unwrap_or_else(|error| panic!("{}: {error}", recorded.display()))
        }
        Err(error) => panic!("{}: {error}", expected.display()),
    }
}

/// Compare whole export lines without assigning meaning to their order or shell quoting.
fn exports(bytes: &[u8], subject: &str) -> BTreeMap<Vec<u8>, Vec<u8>> {
    assert!(!bytes.is_empty(), "{subject}: empty export stream");
    assert_eq!(
        bytes.last(),
        Some(&b'\n'),
        "{subject}: missing final newline"
    );
    let mut exports = BTreeMap::new();
    for line in bytes[..bytes.len() - 1].split(|byte| *byte == b'\n') {
        let assignment = line
            .strip_prefix(b"export ")
            .unwrap_or_else(|| panic!("{subject}: not an export: {line:?}"));
        let equals = assignment
            .iter()
            .position(|byte| *byte == b'=')
            .unwrap_or_else(|| panic!("{subject}: not an assignment: {line:?}"));
        let name = &assignment[..equals];
        assert!(!name.is_empty(), "{subject}: empty export name");
        assert!(
            exports.insert(name.to_vec(), line.to_vec()).is_none(),
            "{subject}: duplicate export {name:?}"
        );
    }
    exports
}

fn scenario_paths() -> Vec<PathBuf> {
    let mut paths: Vec<_> = std::fs::read_dir(SCENARIOS)
        .unwrap_or_else(|error| panic!("{SCENARIOS}: {error}"))
        .map(|entry| entry.expect("scenario directory entry").path())
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no environment scenarios");
    for name in [
        "scopes",
        "imports",
        "unknown",
        "unknown-directory",
        "lookup-failure",
        "buffer-index",
        "invalid-key",
        "word-substitution",
        "json-scalars",
        "literal-substitution",
        "offset-redaction",
        "inherited-environment",
    ] {
        assert!(
            paths
                .iter()
                .any(|path| path.file_name().is_some_and(|part| part == name)),
            "missing environment scenario {name}"
        );
    }
    paths
}

/// A refusal must identify its subject without leaking the offset's value.
fn diagnostic(scenario: &Scenario, bytes: &[u8], subject: &str) {
    let text = std::str::from_utf8(bytes).expect("text diagnostic");
    let required: &[&str] = match scenario.id.as_str() {
        "env/unknown" | "env/unknown-directory" => &["missing"],
        "env/lookup-failure" => &["FAIL", "7"],
        "env/buffer-index" => &["alpha"],
        "env/invalid-key" => &["A-B"],
        "env/offset-redaction" => &["RESULT", "VALUE", "+1"],
        _ => &[],
    };
    for part in required {
        assert!(text.contains(part), "{subject}: missing {part:?}: {text}");
    }
    if scenario.id == "env/offset-redaction" {
        assert!(
            !text.contains("fixture-secret-nonnumeric"),
            "{subject}: diagnostic disclosed the value: {text}"
        );
    }
}

#[test]
fn recorded_environment_streams() {
    for path in scenario_paths() {
        let scenario =
            Scenario::load(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert!(scenario.needs.is_empty(), "{} is deferred", scenario.id);
        let tree =
            fixture::build(&scenario).unwrap_or_else(|error| panic!("{}: {error}", scenario.id));
        let observed = run_rust_steps(&scenario, &tree, Path::new(BINARY))
            .unwrap_or_else(|error| panic!("{}: {error}", scenario.id));
        assert_eq!(observed.len(), scenario.steps.len(), "{}", scenario.id);

        for (index, result) in observed.iter().enumerate() {
            let number = index + 1;
            let subject = format!("{} step {number:02}", scenario.id);
            let exit_bytes = stream(&scenario, number, "exit-code");
            let exit_text = std::str::from_utf8(&exit_bytes).expect("text exit code");
            let exit = parse_exit(exit_text).expect("valid recorded exit code");
            assert_eq!(result.exit, exit, "{subject}: exit");
            let expected = stream(&scenario, number, "stdout");
            if exit == Exit::Code(0) {
                assert_eq!(result.stderr, b"", "{subject}: stderr");
                assert_eq!(
                    exports(&result.stdout, &subject),
                    exports(&expected, &subject),
                    "{subject}: exports"
                );
            } else {
                assert!(expected.is_empty(), "{subject}: expected failure stdout");
                assert!(result.stdout.is_empty(), "{subject}: failure stdout");
                assert!(!result.stderr.is_empty(), "{subject}: missing diagnostic");
                diagnostic(&scenario, &result.stderr, &subject);
            }
        }
    }
}
