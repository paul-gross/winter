//! The doctor probe runners, called directly, with bounded, pinned real-script fixtures.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use winter_workspace_core::{
    Call, CheckStatus, ExtensionSet, Finished, NoTrace, OsFiles, OsPrograms, PinPorts, ProbeResult,
    ProcessEnv, RunPrograms, Workspace, load_workspace, resolve_extensions, run_extension_probes,
    run_workspace_probe,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, invoke};

struct Fixture {
    tree: TempTree,
    workspace: Workspace,
    programs: OsPrograms,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let tree = TempTree::new().expect("isolated tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(config)
            .build()
            .expect("workspace")
            .root;
        let workspace = load_workspace(&OsFiles, &root).expect("loaded workspace");
        let env = ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        let programs = OsPrograms::new(&env, false);
        Self {
            tree,
            workspace,
            programs,
        }
    }

    fn root(&self) -> &Path {
        &self.workspace.root
    }

    fn manifest(&self, source: &str, body: &str) {
        let directory = self.root().join(source);
        fs::create_dir_all(&directory).expect("extension directory");
        fs::write(directory.join("winter-ext.toml"), body).expect("manifest");
    }

    /// An executable `/bin/sh` script at `path` below the root.
    fn script(&self, path: &str, body: &str) {
        self.tree
            .executable(&self.root().join(path), &format!("#!/bin/sh\n{body}\n"))
            .expect("executable script");
    }

    fn set(&self) -> ExtensionSet {
        resolve_extensions(&OsFiles, &self.workspace)
    }

    fn workspace_probe(&self, programs: &dyn RunPrograms) -> Vec<ProbeResult> {
        run_workspace_probe(&ports(programs), &self.workspace)
    }

    fn extension_probes(&self, programs: &dyn RunPrograms) -> Vec<ProbeResult> {
        run_extension_probes(&ports(programs), &self.workspace, &self.set())
    }
}

fn ports(programs: &dyn RunPrograms) -> PinPorts<'_> {
    PinPorts {
        files: &OsFiles,
        writer: &OsFiles,
        programs,
        tracer: &NoTrace,
    }
}

fn config(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("[[standalone_repository]]\nname = '{name}'\n"))
        .collect()
}

fn result(source: &str, name: &str, status: CheckStatus, message: &str) -> ProbeResult {
    ProbeResult {
        source: source.into(),
        name: name.into(),
        status,
        message: message.into(),
        remediation: None,
    }
}

/// Records the script of each call and answers a start failure; it starts nothing.
struct Unstartable(Mutex<Vec<PathBuf>>);

impl Unstartable {
    fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn calls(&self) -> Vec<PathBuf> {
        self.0.lock().expect("calls").clone()
    }
}

impl RunPrograms for Unstartable {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        self.0.lock().expect("calls").push(call.args[0].into());
        Err(io::Error::other("spawn fault"))
    }
}

// Every real-script case has the runner's outer deadline, even though product probes have none.
fn contained(name: &str) {
    let tree = TempTree::new().expect("runner tree");
    let mut invocation = tree.invocation(&std::env::current_exe().expect("test executable"));
    invocation.args = ["--ignored", "--exact", name].map(Into::into).to_vec();
    invocation.env.set("WINTER_TEST_FIXTURE", name);
    invocation.env.set(
        "WINTER_TEST_TMPDIR",
        tree.root().join("tmp").to_str().expect("path"),
    );
    let observed = invoke(invocation).expect("bounded fixture");
    assert_eq!(
        observed.exit,
        winter_workspace_test_support::Exit::Code(0),
        "{observed:?}"
    );
}

macro_rules! case {
    ($test:ident, $fixture:ident, $body:block) => {
        #[test]
        fn $test() {
            contained(stringify!($fixture));
        }
        #[test]
        #[ignore]
        fn $fixture() {
            if std::env::var("WINTER_TEST_FIXTURE").as_deref() != Ok(stringify!($fixture)) {
                return;
            }
            $body
        }
    };
}

case!(
    the_workspace_probe_reads_its_records_in_order_under_project,
    workspace_records_fixture,
    {
        let f = Fixture::new("doctor = 'checks/doctor'\n");
        f.script(
            "checks/doctor",
            "printf '{\"name\":\"seen\",\"status\":\"pass\",\"message\":\"%s|%s|%s\"}\\n' \"$PWD\" \"$WINTER_WORKSPACE_DIR\" \"${WINTER_EXT_DIR-unset}\"\n\
             printf '{\"name\":\"second\",\"status\":\"warn\",\"remediation\":\"r\"}\\n'",
        );
        let root = f.root().display().to_string();
        let mut second = result("project", "second", CheckStatus::Warn, "");
        second.remediation = Some("r".into());
        assert_eq!(
            f.workspace_probe(&f.programs),
            [
                result(
                    "project",
                    "seen",
                    CheckStatus::Pass,
                    &format!("{root}|{root}|unset")
                ),
                second,
            ]
        );
    }
);

#[test]
fn a_workspace_doctor_absent_or_empty_gives_no_result() {
    for config in ["", "doctor = ''\n"] {
        let f = Fixture::new(config);
        let programs = Unstartable::new();
        assert_eq!(f.workspace_probe(&programs), [], "{config:?}");
        assert!(programs.calls().is_empty());
    }
}

case!(
    extension_probes_run_in_order_under_their_prefixes_past_a_failure,
    extension_records_fixture,
    {
        let f = Fixture::new(&config(&["first", "second"]));
        f.manifest("first", "prefix = 'one'\ndoctor = 'doctor'\n");
        f.script(
            "first/doctor",
            "printf '{\"name\":\"seen\",\"status\":\"pass\",\"message\":\"%s|%s|%s|%s|%s|%s\"}\\n' \"$PWD\" \"$WINTER_WORKSPACE_DIR\" \"$WINTER_EXT_DIR\" \"$WINTER_EXT_PREFIX\" \"${WINTER_EXT_CONFIG_DIR+set}\" \"${WINTER_SERVICE_PREFIX+set}\"\n\
             echo down >&2; exit 1",
        );
        f.manifest("second", "doctor = 'doctor'\n");
        f.script(
            "second/doctor",
            "printf '{\"name\":\"up\",\"status\":\"pass\"}\\n'",
        );
        let root = f.root().display().to_string();
        let source = f.root().join("first").display().to_string();
        assert_eq!(
            f.extension_probes(&f.programs),
            [
                result(
                    "one",
                    "seen",
                    CheckStatus::Pass,
                    &format!("{root}|{root}|{source}|one|set|set")
                ),
                result("one", "doctor", CheckStatus::Fail, "down"),
                result("second", "up", CheckStatus::Pass, ""),
            ]
        );
    }
);

case!(
    a_manifest_that_fails_to_load_is_one_fail_and_the_next_still_runs,
    manifest_fixture,
    {
        let f = Fixture::new(&config(&["broken", "plain", "good"]));
        f.manifest("broken", "prefix = 'brk'\ndoctor = 'doctor'\n[provision]\n");
        f.script("broken/doctor", "touch forbidden");
        f.manifest("plain", "");
        f.manifest("good", "prefix = 'ok'\ndoctor = 'doctor'\n");
        f.script(
            "good/doctor",
            "printf '{\"name\":\"up\",\"status\":\"pass\"}\\n'",
        );
        let results = f.extension_probes(&f.programs);
        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[0].source, "broken");
        assert_eq!(results[0].name, "manifest");
        assert_eq!(results[0].status, CheckStatus::Fail);
        assert!(results[0].message.contains("provision"), "{results:?}");
        assert_eq!(results[1], result("ok", "up", CheckStatus::Pass, ""));
        assert!(!f.root().join("forbidden").exists());
    }
);

case!(
    no_extension_probe_runs_under_adoption_none_but_the_workspace_probe_does,
    adoption_none_fixture,
    {
        let f = Fixture::new(&format!(
            "adopt_extensions = 'none'\ndoctor = 'doctor'\n{}",
            config(&["ext"])
        ));
        f.manifest("ext", "doctor = 'doctor'\n");
        f.script("ext/doctor", "touch forbidden");
        f.script(
            "doctor",
            "printf '{\"name\":\"ws\",\"status\":\"pass\"}\\n'",
        );
        assert_eq!(f.extension_probes(&f.programs), []);
        assert!(!f.root().join("forbidden").exists());
        assert_eq!(
            f.workspace_probe(&f.programs),
            [result("project", "ws", CheckStatus::Pass, "")]
        );
    }
);

#[test]
fn preflight_refusals_are_one_fail_each_and_start_nothing() {
    let f = Fixture::new(&config(&["escape", "missing", "mode"]));
    f.manifest("escape", "prefix = 'p-escape'\ndoctor = '../outside'\n");
    f.script("outside", "exit 0");
    f.manifest("missing", "prefix = 'p-missing'\ndoctor = 'gone'\n");
    f.manifest("mode", "prefix = 'p-mode'\ndoctor = 'doctor'\n");
    fs::write(f.root().join("mode/doctor"), b"#!/bin/sh\n").expect("plain file");
    let programs = Unstartable::new();
    let results = f.extension_probes(&programs);
    assert!(programs.calls().is_empty(), "{:?}", programs.calls());
    let shape: Vec<_> = results
        .iter()
        .map(|r| (r.source.as_str(), r.name.as_str(), r.status))
        .collect();
    assert_eq!(
        shape,
        [
            ("p-escape", "doctor", CheckStatus::Fail),
            ("p-missing", "doctor", CheckStatus::Fail),
            ("p-mode", "doctor", CheckStatus::Fail),
        ]
    );
    assert_eq!(results[0].remediation, None);
    assert_eq!(results[1].remediation, None);
    let path = f.root().join("mode/doctor").display().to_string();
    let remediation = results[2].remediation.as_deref().expect("remediation");
    assert!(remediation.contains(&path), "{remediation}");
    assert!(remediation.contains("chmod +x"), "{remediation}");
}

#[test]
fn a_workspace_probe_that_escapes_the_root_starts_nothing() {
    let f = Fixture::new("doctor = '../outside'\n");
    let programs = Unstartable::new();
    let results = f.workspace_probe(&programs);
    assert!(programs.calls().is_empty());
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(
        (results[0].source.as_str(), results[0].name.as_str()),
        ("project", "doctor")
    );
    assert_eq!(results[0].status, CheckStatus::Fail);
}

#[test]
fn a_probe_that_cannot_be_started_is_one_fail_with_the_error() {
    let f = Fixture::new(&format!("doctor = 'doctor'\n{}", config(&["a", "b"])));
    f.script("doctor", "exit 0");
    for name in ["a", "b"] {
        f.manifest(name, &format!("prefix = 'p-{name}'\ndoctor = 'doctor'\n"));
        f.script(&format!("{name}/doctor"), "exit 0");
    }
    let programs = Unstartable::new();
    let mut results = f.workspace_probe(&programs);
    results.extend(f.extension_probes(&programs));
    let shape: Vec<_> = results
        .iter()
        .map(|r| (r.source.as_str(), r.name.as_str(), r.status))
        .collect();
    assert_eq!(
        shape,
        [
            ("project", "doctor", CheckStatus::Fail),
            ("p-a", "doctor", CheckStatus::Fail),
            ("p-b", "doctor", CheckStatus::Fail),
        ]
    );
    for found in &results {
        assert!(found.message.contains("could not be started"), "{found:?}");
        assert!(found.message.contains("spawn fault"), "{found:?}");
        assert_eq!(found.remediation, None);
    }
    assert_eq!(programs.calls().len(), 3);
}

case!(
    a_probe_writing_two_mebibytes_has_every_record_read,
    large_output_fixture,
    {
        let f = Fixture::new("doctor = 'doctor'\n");
        // 32768 records of 64 bytes each: 2 MiB.
        f.script(
            "doctor",
            "i=0; while [ $i -lt 32768 ]; do printf '{\"name\":\"n%05d\",\"status\":\"pass\",\"message\":\"xxxxxxxxxxxxxxxxx\"}\\n' $i; i=$((i+1)); done",
        );
        let results = f.workspace_probe(&f.programs);
        assert_eq!(results.len(), 32768);
        assert!(results.iter().all(|r| r.status == CheckStatus::Pass));
        assert_eq!(results[0].name, "n00000");
        assert_eq!(results[32767].name, "n32767");
    }
);
