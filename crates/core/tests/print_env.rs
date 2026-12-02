//! The printing entry loads and validates before computing, without requesting a file write.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use winter_workspace_core::{
    ConfigError, Diagnostics, EnvCommandError, EnvError, Interrupts, Log, NoTrace, OsFiles,
    OsPrograms, PLACEHOLDER, PinPorts, ProcessEnv, ScopeEnv, WriteFiles, print_env,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[derive(Default)]
struct RefusingWriter(Mutex<Vec<PathBuf>>);

impl RefusingWriter {
    fn refuse<T>(&self, path: &Path) -> io::Result<T> {
        self.0.lock().expect("writer calls").push(path.to_owned());
        Err(io::Error::other("printing must not write"))
    }
}

impl WriteFiles for RefusingWriter {
    fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
        unreachable!()
    }
    fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
        unreachable!()
    }
    fn writable_mode(&self, _: &Path) -> io::Result<u32> {
        unreachable!()
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.refuse(path)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        self.refuse(path)
    }

    fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
        self.refuse(path)
    }

    fn update(
        &self,
        path: &Path,
        _: &mut (dyn FnMut(Option<&[u8]>) -> Option<Vec<u8>> + '_),
    ) -> io::Result<bool> {
        self.refuse(path)
    }
}

fn run(tree: &TempTree, scope: &str, resolve: bool) -> Result<ScopeEnv, EnvCommandError> {
    let env = tree.env();
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(
            env.variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        ),
        false,
    );
    let writer = RefusingWriter::default();
    let ports = PinPorts {
        files: &OsFiles,
        writer: &writer,
        programs: &programs,
        tracer: &NoTrace,
    };
    let before = snapshot(&tree.workspace_dir());
    let mut err = Vec::new();
    let answer = print_env(
        &ports,
        &Interrupts::new(),
        &tree.workspace_dir().join("nested"),
        scope,
        resolve,
        &mut Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        },
    );
    assert!(err.is_empty(), "{err:?}");
    assert!(writer.0.lock().expect("writer calls").is_empty());
    assert_eq!(snapshot(&tree.workspace_dir()), before);
    answer
}

fn fixture(config: &str, state: Option<&str>) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(config);
    if let Some(state) = state {
        builder = builder.state(state);
    }
    builder.build().expect("workspace");
    tree
}

fn value<'a>(env: &'a ScopeEnv, name: &str) -> Option<&'a str> {
    env.vars
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

#[test]
fn workspace_and_recorded_feature_load_local_overrides_and_print_without_writes() {
    let tree = fixture(
        "base_port = 5000\nports_per_env = 10\n",
        Some("[env_index]\nfeature-x = 15\n"),
    );
    WorkspaceBuilder::new(&tree)
        .local_config("service_prefix = \"local\"\n")
        .build()
        .expect("local configuration");
    let workspace = run(&tree, "workspace", false).expect("workspace variables");
    assert_eq!(value(&workspace, "WINTER_SERVICE_PREFIX"), Some("local"));
    assert_eq!(value(&workspace, "WINTER_ENV_INDEX"), Some("0"));
    assert_eq!(value(&workspace, "WINTER_PORT_BASE"), None);
    let feature = run(&tree, "feature-x", false).expect("feature variables");
    assert_eq!(value(&feature, "WINTER_ENV_INDEX"), Some("15"));
    assert_eq!(value(&feature, "WINTER_PORT_BASE"), Some("5150"));
}

#[test]
fn missing_registry_allows_workspace_but_never_allocates_an_alias() {
    let tree = fixture("env_aliases = [\"alpha\"]\n", None);
    run(&tree, "workspace", false).expect("workspace");
    let error = run(&tree, "alpha", false).expect_err("unrecorded alias");
    assert!(matches!(error, EnvCommandError::Env(error) if matches!(
        &*error, EnvError::UnknownScope { scope } if scope == "alpha"
    )));
}

#[test]
fn whole_configuration_refusal_precedes_bad_registry_and_unknown_scope() {
    let tree = fixture("adopt_extensions = \"some\"\n", Some("["));
    let error = run(&tree, "unknown", true).expect_err("configuration refusal");
    assert!(matches!(error, EnvCommandError::Config(error) if matches!(
        *error, ConfigError::InvalidChoice { .. }
    )));
}

#[test]
fn bad_registry_precedes_workspace_and_unknown_scope_computation() {
    let tree = fixture("", Some("["));
    for scope in ["workspace", "unknown"] {
        let error = run(&tree, scope, true).expect_err("registry refusal");
        assert!(matches!(error, EnvCommandError::Config(error) if matches!(
            &*error, ConfigError::FileRead { path, .. }
                if path == &tree.workspace_dir().join(".winter/state.toml")
        )));
    }
}

#[test]
fn recorded_index_refusal_precedes_lookup() {
    let tree = fixture(
        "[env.feature.vars]\nTOKEN = { command = \"never-exists\" }\n",
        Some("[env_index]\nfeature-x = 0\n"),
    );
    let error = run(&tree, "feature-x", true).expect_err("index refusal");
    assert!(matches!(error, EnvCommandError::Env(error) if matches!(
        *error, EnvError::RecordedIndex { index: 0, .. }
    )));
}

#[test]
fn printing_masks_or_resolves_command_entries() {
    let tree = fixture(
        "[env.workspace.vars]\nTOKEN = { command = \"printf resolved\" }\n",
        None,
    );
    let masked = run(&tree, "workspace", false).expect("masked variables");
    assert_eq!(value(&masked, "TOKEN"), Some(PLACEHOLDER));
    let resolved = run(&tree, "workspace", true).expect("resolved variables");
    assert_eq!(value(&resolved, "TOKEN"), Some("resolved"));
}

#[test]
fn resolution_failures_keep_their_typed_env_error() {
    let tree = fixture(
        "[env.workspace.vars]\nTOKEN = { command = \"never-exists\" }\n",
        None,
    );
    let error = run(&tree, "workspace", true).expect_err("lookup refusal");
    assert!(matches!(error, EnvCommandError::Env(error) if matches!(
        *error, EnvError::Resolution(_)
    )));
}
