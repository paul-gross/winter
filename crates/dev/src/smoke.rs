//! `cargo dev release smoke` and `cargo dev dist smoke`: judges one target's staged package as the launcher's
//! installer would, then runs the packaged executable natively, before anything is announced.
//!
//! The judgement is three stages, each a stop. `input` and `checksum` look at the three staged files and the
//! request; `archive` reads the archive to the end of its stream under the installer's limits, writing nothing; only
//! a package that passed both is extracted and run. A stage reports every failure of its own. After the extraction,
//! `run` and the platform's check both report. The executable runs in a cleared environment with disposable homes,
//! and every child has a deadline through [`crate::step`].
//!
//! The host target and the limits are parameters of [`judge`], so tests reach the macOS rules on Linux and each
//! limit at a small size.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::architecture::component_declaration;
use crate::dist::{self, APP, EXECUTABLE, TARGETS};
use crate::step::{self, Captured};

/// The macOS deployment target the release builds require; `.cargo/config.toml` forces the same value.
pub const MACOS_MINIMUM: &str = "15.0";

/// The images the Linux executable runs in, each pinned by the digest of its multi-architecture index.
pub const IMAGES: [&str; 2] = [
    "alpine:3@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf",
    "debian:oldstable-slim@sha256:9edc463cb71d29a0ca408fa1959c4123379438970d62f4760fa19da805b14933",
];

/// The checksum file that lists every target's archive.
const AGGREGATE: &str = "sha256.sum";

/// The most bytes of it the smoke reads; the installer reads only the line of its own archive.
const AGGREGATE_LIMIT: u64 = 1 << 20;

/// The bounds the installer holds an archive to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The most bytes of the compressed archive.
    pub archive: u64,
    /// The most bytes the archive decodes to.
    pub decoded: u64,
    /// The most memory the decoder may use, in bytes.
    pub decoder_memory: u64,
    /// The most bytes of the checksum file beside the archive.
    pub sidecar: u64,
    /// The most bytes of the `component.toml` inside it.
    pub declaration: u64,
}

impl Limits {
    /// The installer's own bounds.
    pub const INSTALLER: Limits = Limits {
        archive: 512 << 20,
        decoded: 1 << 30,
        decoder_memory: 256 << 20,
        sidecar: 4 << 10,
        declaration: 1 << 20,
    };
}

/// What the judgement is made on, apart from the package.
pub struct Host<'a> {
    /// The release target of the machine the judgement runs on.
    pub target: &'a str,
    /// One variable of the driver's environment; tools are found through its `PATH`.
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    pub limits: Limits,
    /// The directory the extraction and the run's homes are made under; they are removed when the judgement ends.
    pub scratch: &'a Path,
    /// How long each child may run.
    pub deadline: Duration,
}

/// One failed check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub check: &'static str,
    pub detail: String,
}

impl Failure {
    fn new(check: &'static str, detail: impl Into<String>) -> Self {
        Self {
            check,
            detail: detail.into(),
        }
    }

    /// The line that reports it for `target`, all on one line.
    pub fn line(&self, target: &str) -> String {
        let detail = self.detail.trim().replace('\n', "\\n").replace('\r', "\\r");
        format!("release-smoke: {target}: {}: {detail}", self.check)
    }
}

/// The directory an archive of `target` holds.
fn root_of(target: &str) -> String {
    format!("{APP}-{target}")
}

/// Judges the staged package of `target` in `dir` against `tag`.
pub fn judge(dir: &Path, target: &str, tag: &str, host: &Host) -> Vec<Failure> {
    let staged = match stage_one(dir, target, tag, host) {
        Ok(staged) => staged,
        Err(failures) => return failures,
    };
    let root = root_of(target);
    if let Err(failures) = read_archive(&staged.archive, &root, &host.limits, None) {
        return failures;
    }
    let scratch = match tempfile::tempdir_in(host.scratch) {
        Ok(scratch) => scratch,
        Err(e) => {
            return vec![Failure::new(
                "input",
                format!("cannot create a scratch directory: {e}"),
            )];
        }
    };
    let extracted = scratch.path().join("extracted");
    if let Err(failures) = read_archive(&staged.archive, &root, &host.limits, Some(&extracted)) {
        return failures;
    }
    let tree = Tree {
        root: extracted.join(&root),
        exe: extracted.join(&root).join(EXECUTABLE),
        home: scratch.path().join("home"),
        work: scratch.path().join("work"),
        version: tag.trim_start_matches('v').to_owned(),
    };
    let mut failures = Vec::new();
    for dir in [&tree.home, &tree.work] {
        if let Err(e) = fs::create_dir_all(dir) {
            return vec![Failure::new(
                "run",
                format!("cannot create {}: {e}", dir.display()),
            )];
        }
    }
    check_run(&tree, host, &mut failures);
    if target.contains("linux") {
        check_linux(&tree, host, &mut failures);
    } else {
        check_macos(&tree, host, &mut failures);
    }
    failures
}

/// What stage one found.
struct Staged {
    archive: PathBuf,
}

/// The `input` and `checksum` stage, with the bounds on the staged files.
fn stage_one(dir: &Path, target: &str, tag: &str, host: &Host) -> Result<Staged, Vec<Failure>> {
    let mut failures = Vec::new();
    if crate::release::parse_tag(tag).is_none() {
        failures.push(Failure::new(
            "input",
            format!("the tag `{tag}` is not vX.Y.Z or vX.Y.Z-rc.N"),
        ));
    }
    if !TARGETS.contains(&target) {
        failures.push(Failure::new(
            "input",
            format!("`{target}` is not a release target"),
        ));
        return Err(failures);
    }
    if target != host.target {
        failures.push(Failure::new(
            "input",
            format!(
                "this host builds {}, not {target}; an emulated run would not show the target",
                host.target
            ),
        ));
    }
    let archive_name = dist::archive_name(target);
    let sidecar_name = format!("{archive_name}.sha256");
    let archive = dir.join(&archive_name);
    let sidecar = dir.join(&sidecar_name);
    let aggregate = dir.join(AGGREGATE);
    let mut sizes = BTreeMap::new();
    for path in [&archive, &sidecar, &aggregate] {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                sizes.insert(path.clone(), meta.len());
            }
            _ => failures.push(Failure::new(
                "input",
                format!("{} is not a staged regular file", path.display()),
            )),
        }
    }
    if !failures.is_empty() {
        return Err(failures);
    }

    let limits = &host.limits;
    if sizes[&archive] > limits.archive {
        failures.push(Failure::new(
            "archive",
            format!("{archive_name} is larger than {} bytes", limits.archive),
        ));
    }
    if sizes[&sidecar] > limits.sidecar {
        failures.push(Failure::new(
            "archive",
            format!("{sidecar_name} is larger than {} bytes", limits.sidecar),
        ));
    }
    if sizes[&aggregate] > AGGREGATE_LIMIT {
        failures.push(Failure::new(
            "checksum",
            format!("{AGGREGATE} is larger than {AGGREGATE_LIMIT} bytes"),
        ));
    }
    if !failures.is_empty() {
        return Err(failures);
    }

    let text = |path: &Path| {
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
    };
    match (digest_of(&archive), text(&sidecar), text(&aggregate)) {
        (Ok(digest), Ok(sidecar_text), Ok(aggregate_text)) => {
            for detail in dist::checksum_faults(
                &archive_name,
                &digest,
                Some(&sidecar_text),
                Some(&aggregate_text),
            ) {
                failures.push(Failure::new(
                    "checksum",
                    format!("{archive_name}: {detail}"),
                ));
            }
        }
        (digest, sidecar_text, aggregate_text) => {
            for e in [digest.err(), sidecar_text.err(), aggregate_text.err()]
                .into_iter()
                .flatten()
            {
                failures.push(Failure::new("checksum", e));
            }
        }
    }
    if failures.is_empty() {
        Ok(Staged { archive })
    } else {
        Err(failures)
    }
}

fn digest_of(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(format!("{:x}", hash.finalize())),
            Ok(n) => hash.update(&buffer[..n]),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        }
    }
}

/// Counts what a reader decodes and fails it past `limit`.
struct Counting<R> {
    inner: R,
    count: u64,
    limit: u64,
    exceeded: Rc<Cell<bool>>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count += n as u64;
        if self.count > self.limit {
            self.exceeded.set(true);
            return Err(io::Error::other("the decoded size limit is exceeded"));
        }
        Ok(n)
    }
}

/// `path` relative to the top-level directory `root`, or why it lies outside it.
fn confine(path: &[u8], root: &str) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    let outside = || {
        format!(
            "the archive path {:?} is not inside {root}/",
            String::from_utf8_lossy(path)
        )
    };
    let mut components = Path::new(std::ffi::OsStr::from_bytes(path)).components();
    if components.next() != Some(Component::Normal(std::ffi::OsStr::new(root))) {
        return Err(outside());
    }
    let mut relative = PathBuf::new();
    for component in components {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(outside());
            }
        }
    }
    Ok(relative)
}

/// Reads `archive` to the end of its stream under `limits` and answers every fault of it, as the installer would
/// judge it and then some: exactly the six files, each once, and no directory but `root`. With `extract` the six
/// files are written under `extract/<root>`; without it nothing is written.
fn read_archive(
    archive: &Path,
    root: &str,
    limits: &Limits,
    extract: Option<&Path>,
) -> Result<(), Vec<Failure>> {
    let fail = |detail: String| Failure::new("archive", detail);
    let file = fs::File::open(archive)
        .map_err(|e| vec![fail(format!("cannot read {}: {e}", archive.display()))])?;
    let memory_kb = u32::try_from(limits.decoder_memory / 1024).unwrap_or(u32::MAX);
    let exceeded = Rc::new(Cell::new(false));
    let decoded = Counting {
        inner: lzma_rust2::XzReader::new_mem_limit(file, false, memory_kb),
        count: 0,
        limit: limits.decoded,
        exceeded: Rc::clone(&exceeded),
    };
    let unreadable = |e: io::Error| {
        if exceeded.get() {
            vec![fail(format!(
                "the archive unpacks to more than {} bytes",
                limits.decoded
            ))]
        } else {
            vec![fail(format!("the archive cannot be read: {e}"))]
        }
    };
    let dest = extract.map(|extract| extract.join(root));
    if let Some(dest) = &dest {
        fs::create_dir_all(dest)
            .map_err(|e| vec![fail(format!("cannot create {}: {e}", dest.display()))])?;
    }

    let mut faults = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut root_entries = 0;
    let mut tar = tar::Archive::new(decoded);
    for item in tar.entries().map_err(unreadable)? {
        let mut item = item.map_err(unreadable)?;
        let path = item.path_bytes().into_owned();
        let shown = String::from_utf8_lossy(&path).into_owned();
        let kind = item.header().entry_type();
        if !matches!(kind, tar::EntryType::Regular | tar::EntryType::Directory) {
            faults.push(fail(format!(
                "the archive holds {} {shown:?}, which is neither a file nor a directory",
                kind_name(kind)
            )));
            continue;
        }
        let relative = match confine(&path, root) {
            Ok(relative) => relative,
            Err(e) => {
                faults.push(fail(e));
                continue;
            }
        };
        if kind == tar::EntryType::Directory {
            if relative.as_os_str().is_empty() {
                root_entries += 1;
            } else {
                faults.push(fail(format!(
                    "the archive holds the directory {shown:?}; only {root} may be one"
                )));
            }
            continue;
        }
        let name = match relative.to_str() {
            Some(name) if !name.is_empty() && !name.contains('/') => name.to_owned(),
            _ => {
                faults.push(fail(format!("the archive holds the extra entry {shown:?}")));
                continue;
            }
        };
        if !dist::expected_members().contains(&name) {
            faults.push(fail(format!("the archive holds the extra entry {name}")));
            continue;
        }
        *counts.entry(name.clone()).or_default() += 1;
        let mode = item.header().mode().map_err(unreadable)?;
        if name == EXECUTABLE && mode & 0o100 == 0 {
            faults.push(fail(format!(
                "the archive's {name} does not have its owner execute bit set"
            )));
        }
        if name == "component.toml" {
            let mut text = Vec::new();
            (&mut item)
                .take(limits.declaration + 1)
                .read_to_end(&mut text)
                .map_err(unreadable)?;
            if text.len() as u64 > limits.declaration {
                faults.push(fail(format!(
                    "the archive's component.toml is larger than {} bytes",
                    limits.declaration
                )));
                io::copy(&mut item, &mut io::sink()).map_err(unreadable)?;
            } else if !component_declaration(&String::from_utf8_lossy(&text)) {
                faults.push(fail(
                    "the archive's component.toml must contain only handoff 1 and the workspace executable".into(),
                ));
            }
            if let Some(dest) = &dest {
                write_file(&dest.join(&name), mode, &text)
                    .map_err(|e| vec![fail(format!("cannot write {name}: {e}"))])?;
            }
        } else if let Some(dest) = &dest {
            let mut bytes = Vec::new();
            item.read_to_end(&mut bytes).map_err(unreadable)?;
            write_file(&dest.join(&name), mode, &bytes)
                .map_err(|e| vec![fail(format!("cannot write {name}: {e}"))])?;
        } else {
            io::copy(&mut item, &mut io::sink()).map_err(unreadable)?;
        }
    }
    // Reading to the end checks the stream's own integrity and counts what follows the last entry.
    io::copy(&mut tar.into_inner(), &mut io::sink()).map_err(unreadable)?;

    if root_entries > 1 {
        faults.push(fail(format!(
            "the archive holds {root} {root_entries} times"
        )));
    }
    for name in dist::expected_members() {
        match counts.get(&name).copied().unwrap_or_default() {
            1 => {}
            0 => faults.push(fail(format!("the archive omits {name}"))),
            n => faults.push(fail(format!("the archive holds {name} {n} times"))),
        }
    }
    if faults.is_empty() {
        Ok(())
    } else {
        Err(faults)
    }
}

fn kind_name(kind: tar::EntryType) -> &'static str {
    match kind {
        tar::EntryType::Symlink => "a symbolic link",
        tar::EntryType::Link => "a hard link",
        tar::EntryType::Char => "a character device",
        tar::EntryType::Block => "a block device",
        tar::EntryType::Fifo => "a fifo",
        _ => "an entry of an unsupported kind",
    }
}

fn write_file(path: &Path, mode: u32, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    drop(file);
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o755))
}

/// The extracted package.
struct Tree {
    root: PathBuf,
    exe: PathBuf,
    home: PathBuf,
    work: PathBuf,
    version: String,
}

/// The `name` tool, found through the `PATH` of the driver's environment.
fn tool(name: &str, host: &Host) -> Result<PathBuf, String> {
    let path = (host.env)("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| format!("cannot find {name} on PATH"))
}

fn run_tool(name: &str, args: &[OsString], host: &Host) -> Result<Captured, String> {
    let program = tool(name, host)?;
    step::run_captured(&program, args, None, None, host.deadline)
}

/// The environment the packaged executable runs in: the system `PATH` and locale, and homes that are disposable.
fn confined_env(tree: &Tree, host: &Host) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("HOME".into(), tree.home.clone().into()),
        ("TMPDIR".into(), tree.work.clone().into()),
    ];
    for (name, dir) in [
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
    ] {
        env.push((name.into(), tree.home.join(dir).into()));
    }
    for name in ["LANG", "LC_ALL"] {
        if let Some(value) = (host.env)(name) {
            env.push((name.into(), value));
        }
    }
    env
}

/// The faults of what `--help` and `--version` answered, as `answer` gives them for an argument. With a
/// `version` the answers are also judged for their content; without one they need only succeed.
fn answer_faults(
    place: &str,
    version: Option<&str>,
    answer: &dyn Fn(&str) -> Result<Captured, String>,
) -> Vec<String> {
    let mut faults = Vec::new();
    match answer("--help") {
        Err(e) => faults.push(format!("{place}: {EXECUTABLE} --help: {e}")),
        Ok(out) if !out.success => faults.push(format!(
            "{place}: {EXECUTABLE} --help failed with {}: {}",
            out.status,
            out.stderr.trim()
        )),
        Ok(out) => {
            let lists = version.is_none()
                || out
                    .stdout
                    .split(|c: char| !c.is_alphanumeric() && c != '-')
                    .any(|word| word == "context");
            if !lists {
                faults.push(format!(
                    "{place}: {EXECUTABLE} --help does not list context"
                ));
            }
        }
    }
    let want = format!("{APP} {}", version.unwrap_or_default());
    match answer("--version") {
        Err(e) => faults.push(format!("{place}: {EXECUTABLE} --version: {e}")),
        Ok(out) if !out.success => faults.push(format!(
            "{place}: {EXECUTABLE} --version failed with {}: {}",
            out.status,
            out.stderr.trim()
        )),
        Ok(out) if version.is_some() && out.stdout.trim_end_matches('\n') != want => {
            faults.push(format!(
                "{place}: {EXECUTABLE} --version printed {:?}, expected {want:?}",
                out.stdout.trim_end()
            ))
        }
        Ok(_) => {}
    }
    faults
}

fn check_run(tree: &Tree, host: &Host, failures: &mut Vec<Failure>) {
    let env = confined_env(tree, host);
    let answer = |arg: &str| {
        step::run_captured(
            &tree.exe,
            &[arg.into()],
            Some(&env),
            Some(&tree.work),
            host.deadline,
        )
    };
    failures.extend(
        answer_faults("on the host", Some(&tree.version), &answer)
            .into_iter()
            .map(|detail| Failure::new("run", detail)),
    );
}

fn check_linux(tree: &Tree, host: &Host, failures: &mut Vec<Failure>) {
    let mut fail = |detail: String| failures.push(Failure::new("linux", detail));
    for (flags, token, meaning) in [
        ("-d", "NEEDED", "is dynamically linked"),
        ("-l", "INTERP", "names a dynamic loader"),
    ] {
        match run_tool("readelf", &[flags.into(), tree.exe.clone().into()], host) {
            Err(e) => fail(format!("readelf {flags}: {e}")),
            Ok(out) if !out.success => fail(format!(
                "readelf {flags} failed with {}: {}",
                out.status,
                out.stderr.trim()
            )),
            Ok(out) => {
                if let Some(line) = out.stdout.lines().find(|line| line.contains(token)) {
                    fail(format!("the executable {meaning}: {}", line.trim()));
                }
            }
        }
    }
    let mount = format!("{}:/winter:ro", tree.root.display());
    for image in IMAGES {
        let answer = |arg: &str| {
            let args: Vec<OsString> = [
                "run",
                "--quiet",
                "--rm",
                "--network",
                "none",
                "-v",
                &mount,
                image,
                &format!("/winter/{EXECUTABLE}"),
                arg,
            ]
            .map(OsString::from)
            .into();
            run_tool("docker", &args, host)
        };
        for detail in answer_faults(image, None, &answer) {
            fail(detail);
        }
    }
}

fn check_macos(tree: &Tree, host: &Host, failures: &mut Vec<Failure>) {
    let mut fail = |detail: String| failures.push(Failure::new("macos", detail));
    match run_tool("codesign", &["-v".into(), tree.exe.clone().into()], host) {
        Err(e) => fail(format!("codesign -v: {e}")),
        Ok(out) if !out.success => fail(format!(
            "codesign -v failed with {}: {}",
            out.status,
            out.stderr.trim()
        )),
        Ok(_) => {}
    }
    match run_tool("otool", &["-l".into(), tree.exe.clone().into()], host) {
        Err(e) => fail(format!("otool -l: {e}")),
        Ok(out) if !out.success => fail(format!(
            "otool -l failed with {}: {}",
            out.status,
            out.stderr.trim()
        )),
        Ok(out) => {
            let minimums: Vec<&str> = out
                .stdout
                .lines()
                .filter_map(|line| line.trim().strip_prefix("minos "))
                .map(str::trim)
                .collect();
            if minimums.is_empty() {
                fail("otool -l reports no minimum OS version".into());
            } else if let Some(other) = minimums.iter().find(|m| **m != MACOS_MINIMUM) {
                fail(format!(
                    "the minimum OS version is {other}, not {MACOS_MINIMUM}"
                ));
            }
        }
    }
}

/// Runs the judgement and writes one line per failure, then `release-smoke: <target>: ok` when there is none.
/// Answers 1 for any failure and 0 otherwise.
pub fn report(dir: &Path, target: &str, tag: &str, host: &Host, err: &mut dyn Write) -> u8 {
    let failures = judge(dir, target, tag, host);
    for failure in &failures {
        let _ = writeln!(err, "{}", failure.line(target));
    }
    if failures.is_empty() {
        let _ = writeln!(err, "release-smoke: {target}: ok");
        0
    } else {
        1
    }
}

/// `cargo dev release smoke <dir> <target> <tag>`: the real host target and the installer's limits.
pub fn release(
    dir: &Path,
    target: &str,
    tag: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
    err: &mut dyn Write,
) -> u8 {
    let host = match dist::host_target(std::env::consts::OS, std::env::consts::ARCH) {
        Ok(host) => host,
        Err(e) => {
            let _ = writeln!(err, "release-smoke: {target}: input: {e}");
            return 1;
        }
    };
    let scratch = std::env::temp_dir();
    let host = Host {
        target: host,
        env,
        limits: Limits::INSTALLER,
        scratch: &scratch,
        deadline: step::STEP_DEADLINE,
    };
    report(dir, target, tag, &host, err)
}

/// `cargo dev dist smoke`: the package `cargo dev dist build` left in `target/distrib` of `root`, for the host's
/// target and the tag of the workspace version.
pub fn dist(root: &Path, env: &dyn Fn(&str) -> Option<OsString>, err: &mut dyn Write) -> u8 {
    let version = fs::read_to_string(root.join("Cargo.toml"))
        .map_err(|e| format!("cannot read Cargo.toml: {e}"))
        .and_then(|text| {
            dist::workspace_version(&text)
                .ok_or_else(|| "Cargo.toml: no [workspace.package] version".to_owned())
        });
    let host = dist::host_target(std::env::consts::OS, std::env::consts::ARCH);
    match (host, version) {
        (Ok(host), Ok(version)) => release(
            &root.join("target/distrib"),
            host,
            &format!("v{version}"),
            env,
            err,
        ),
        (host, version) => {
            let detail = host.err().or(version.err()).unwrap_or_default();
            let _ = writeln!(err, "release-smoke: dist: input: {detail}");
            1
        }
    }
}
