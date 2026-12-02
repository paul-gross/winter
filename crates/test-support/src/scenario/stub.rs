//! The programs a scenario stubs, and the calls they leave.
//!
//! A [`Stub`] is a `/bin/sh` script the fixture builder writes into `<ROOT>/bin`, first on the pinned
//! `PATH`. Each call to it claims the next free number under `<ROOT>/calls/` with an atomic `mkdir`, so
//! calls are numbered in the order they started, writes its raw facts into that directory, and last makes
//! the file `ready`. The script records raw facts only: the arguments NUL-terminated, so a space, a quote,
//! or a newline survives byte for byte; the working directory; each listed variable that is set, as
//! `NAME=value` NUL-terminated, so unset differs from empty; and the count of the bytes of stdin. It then
//! prints the declared `stdout` and exits with the declared code. Nothing declared is spliced into the
//! script unquoted.
//!
//! [`collect`] reads those facts after a step, decodes them into [`Call`]s with the root replaced by
//! `<ROOT>`, numbered from 1 in claim order, and empties `<ROOT>/calls/` for the next step. A call that was
//! claimed and never made ready, or whose facts do not decode, is an error that names it: a call is never
//! dropped. [`Call::to_json`] and [`Call::from_json`] are the stored form, `calls/<nnn>.json`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use super::model::Stub;
use super::normalize;

/// The directory of the calls, relative to the root of the tree.
const CALLS_DIRECTORY: &str = "calls";
/// The file of a call directory that is made last.
const READY: &str = "ready";
/// The raw facts of a call.
const ARGV: &str = "argv";
const CWD: &str = "cwd";
const ENV: &str = "env";
const STDIN: &str = "stdin";

/// One call to a stubbed program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub program: String,
    pub argv: Vec<String>,
    pub cwd: String,
    /// Exactly the variables the stub lists that were set.
    pub env: BTreeMap<String, String>,
    /// Stored, and not compared.
    pub stdin_bytes: u64,
}

/// Why the calls of a step could not be read.
#[derive(Debug)]
pub struct CallError {
    /// The call directory, or the calls directory.
    pub call: String,
    pub reason: String,
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "call {}: {}", self.call, self.reason)
    }
}

impl std::error::Error for CallError {}

/// Whether `name` is a shell variable name: `[A-Za-z_][A-Za-z0-9_]*`.
pub fn is_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(first) if first == b'_' || first.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

/// `text` as one single-quoted shell word.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The script of `stub`, for a tree whose root is `root`.
pub fn script(stub: &Stub, root: &Path) -> String {
    let calls = format!("{}/{CALLS_DIRECTORY}", root.display());
    let mut text = String::from("#!/bin/sh\n");
    let _ = writeln!(text, "d={}", quoted(&calls));
    text.push_str(
        "n=1\nwhile :; do\n  c=\"$d/$(printf '%03d' \"$n\")\"\n  mkdir \"$c\" 2>/dev/null && break\n  \
         n=$((n + 1))\n  [ \"$n\" -gt 9999 ] && exit 127\ndone\n",
    );
    let _ = writeln!(text, ": > \"$c/{ARGV}\"");
    let _ = writeln!(
        text,
        "if [ \"$#\" -gt 0 ]; then printf '%s\\0' \"$@\" > \"$c/{ARGV}\"; fi"
    );
    let _ = writeln!(
        text,
        "printf '%s' {} > \"$c/{PROGRAM}\"",
        quoted(&stub.name)
    );
    let _ = writeln!(text, "pwd -P > \"$c/{CWD}\"");
    let _ = writeln!(text, ": > \"$c/{ENV}\"");
    for name in &stub.env {
        let _ = writeln!(
            text,
            "if [ \"${{{name}+set}}\" = set ]; then printf '%s=%s\\0' {} \"${name}\" >> \"$c/{ENV}\"; fi",
            quoted(name)
        );
    }
    let _ = writeln!(text, "cat | wc -c > \"$c/{STDIN}\"");
    let _ = writeln!(text, ": > \"$c/{READY}.part\"");
    let _ = writeln!(text, "mv \"$c/{READY}.part\" \"$c/{READY}\"");
    if let Some(stdout) = &stub.stdout {
        let _ = writeln!(text, "printf '%s' {}", quoted(stdout));
    }
    let _ = writeln!(text, "exit {}", stub.exit);
    text
}

/// The calls the stubs left under `<root>/calls/`, in start order, with the root replaced; the directory
/// is empty afterwards.
pub fn collect(root: &Path, stubs: &[Stub]) -> Result<Vec<Call>, CallError> {
    let calls = root.join(CALLS_DIRECTORY);
    let fail = |call: &str, reason: String| CallError {
        call: call.to_owned(),
        reason,
    };
    let entries = std::fs::read_dir(&calls).map_err(|e| fail("calls", e.to_string()))?;
    let mut numbered = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| fail("calls", e.to_string()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        match name.parse::<u32>() {
            Ok(number) if name.bytes().all(|byte| byte.is_ascii_digit()) => {
                numbered.push((number, name));
            }
            _ => return Err(fail(&name, "is no call directory".to_owned())),
        }
    }
    numbered.sort();
    let mut found = Vec::with_capacity(numbered.len());
    for (_, name) in &numbered {
        let directory = calls.join(name);
        let read = |file: &str| {
            std::fs::read(directory.join(file)).map_err(|e| fail(name, format!("{file}: {e}")))
        };
        if !directory.join(READY).is_file() {
            return Err(fail(name, "was started and never finished".to_owned()));
        }
        found.push(decode(name, root, stubs, &read)?);
    }
    for (_, name) in &numbered {
        std::fs::remove_dir_all(calls.join(name)).map_err(|e| fail(name, e.to_string()))?;
    }
    Ok(found)
}

fn decode(
    name: &str,
    root: &Path,
    stubs: &[Stub],
    read: &dyn Fn(&str) -> Result<Vec<u8>, CallError>,
) -> Result<Call, CallError> {
    let fail = |reason: String| CallError {
        call: name.to_owned(),
        reason,
    };
    let text = |bytes: &[u8], what: &str| {
        String::from_utf8(normalize::root(bytes, root))
            .map_err(|_| fail(format!("{what} is not UTF-8")))
    };
    let terminated = |bytes: Vec<u8>, what: &str| -> Result<Vec<String>, CallError> {
        if !bytes.is_empty() && bytes.last() != Some(&0) {
            return Err(fail(format!("{what} is cut short")));
        }
        let mut parts: Vec<&[u8]> = bytes.split(|byte| *byte == 0).collect();
        parts.pop();
        parts.into_iter().map(|part| text(part, what)).collect()
    };
    let argv = terminated(read(ARGV)?, "an argument")?;
    let mut cwd = read(CWD)?;
    if cwd.last() == Some(&b'\n') {
        cwd.pop();
    }
    let cwd = text(&cwd, "the working directory")?;
    let mut env = BTreeMap::new();
    for entry in terminated(read(ENV)?, "a variable")? {
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| fail(format!("{entry:?} is no variable")))?;
        env.insert(key.to_owned(), value.to_owned());
    }
    let count = String::from_utf8_lossy(&read(STDIN)?).trim().to_owned();
    let stdin_bytes = count
        .parse()
        .map_err(|_| fail(format!("{count:?} is no byte count")))?;
    // The program is the one script that was started: the stubs differ in the variables they list, and the
    // collector cannot tell them apart by the facts, so each script also names itself.
    let program = String::from_utf8_lossy(&read(PROGRAM)?).into_owned();
    if !stubs.iter().any(|stub| stub.name == program) {
        return Err(fail(format!("{program:?} is no stubbed program")));
    }
    Ok(Call {
        program,
        argv,
        cwd,
        env,
        stdin_bytes,
    })
}

/// The file that names the program.
const PROGRAM: &str = "program";

impl Call {
    /// This call as `calls/<nnn>.json`: keys sorted, a line end after the object.
    pub fn to_json(&self) -> String {
        let value = serde_json::json!({
            "program": self.program,
            "argv": self.argv,
            "cwd": self.cwd,
            "env": self.env,
            "stdin_bytes": self.stdin_bytes,
        });
        let mut text = serde_json::to_string_pretty(&value).unwrap_or_default();
        text.push('\n');
        text
    }

    /// The call `text`, the content of a `calls/<nnn>.json`, stands for.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let object = value.as_object().ok_or("not a JSON object")?;
        if object.len() != 5 {
            return Err("does not hold exactly program, argv, cwd, env, stdin_bytes".to_owned());
        }
        let string = |key: &str| {
            object
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or(format!("{key} is not a string"))
        };
        let argv = object
            .get("argv")
            .and_then(serde_json::Value::as_array)
            .ok_or("argv is not an array")?
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or("an argument is not a string")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let env = object
            .get("env")
            .and_then(serde_json::Value::as_object)
            .ok_or("env is not an object")?
            .iter()
            .map(|(key, value)| {
                value
                    .as_str()
                    .map(|value| (key.clone(), value.to_owned()))
                    .ok_or("a variable is not a string")
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let stdin_bytes = object
            .get("stdin_bytes")
            .and_then(serde_json::Value::as_u64)
            .ok_or("stdin_bytes is not a count")?;
        Ok(Self {
            program: string("program")?,
            argv,
            cwd: string("cwd")?,
            env,
            stdin_bytes,
        })
    }
}
