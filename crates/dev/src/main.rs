use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Cargo can reuse a binary compiled in a different checkout when the
    // target directory is shared. Use the invoking package at run time.
    let root = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
        .join("../..");
    ExitCode::from(winter_workspace_dev::main_with(
        &args,
        &|key| std::env::var_os(key),
        &root,
    ))
}
