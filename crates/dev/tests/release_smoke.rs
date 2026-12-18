//! `cargo dev release smoke`, judged on fixture packages built in a scratch directory: archives written with the
//! installer's own reader crates, and stand-ins for the packaged executable, `readelf`, `docker`, `codesign` and
//! `otool`. Nothing here needs the network, and the stand-in executable records every time it runs.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lzma_rust2::{XzOptions, XzWriter};
use sha2::{Digest, Sha256};
use winter_workspace_dev::smoke::{self, Failure, Host, IMAGES, Limits, MACOS_MINIMUM};

const LINUX: &str = "x86_64-unknown-linux-musl";
const MACOS: &str = "aarch64-apple-darwin";
const TAG: &str = "v0.1.0";
const COMMITTED: [&str; 5] = [
    "CHANGELOG.md",
    "LICENSE",
    "README.md",
    "THIRD-PARTY-NOTICES.md",
    "component.toml",
];
const DECLARATION: &str = "handoff = 1\nexecutable = \"winter-workspace\"\n";

/// One archive entry. The path is raw so that a fixture can spell what a builder would refuse.
#[derive(Clone)]
struct Entry {
    path: String,
    kind: tar::EntryType,
    mode: u32,
    data: Vec<u8>,
    link: Option<String>,
}

fn file(path: &str, mode: u32, data: &[u8]) -> Entry {
    Entry {
        path: path.to_owned(),
        kind: tar::EntryType::Regular,
        mode,
        data: data.to_vec(),
        link: None,
    }
}

fn directory(path: &str) -> Entry {
    Entry {
        kind: tar::EntryType::Directory,
        ..file(path, 0o755, b"")
    }
}

fn link(path: &str, kind: tar::EntryType, to: &str) -> Entry {
    Entry {
        kind,
        link: Some(to.to_owned()),
        ..file(path, 0o777, b"")
    }
}

/// The executable that stands in for the packaged one: it records its runs, its environment and its working
/// directory, and answers as the real one does unless told otherwise.
fn executable(record: &Path, version: &str, help: &str, exit: u8) -> Vec<u8> {
    format!(
        "#!/bin/sh\n: >> '{record}'\ncase \"$1\" in\n  --help) [ -e '{record}.env' ] || {{ env; pwd; }} > '{record}.env'; echo '{help}'; exit {exit} ;;\n  --version) echo 'winter-workspace {version}'; exit {exit} ;;\nesac\n",
        record = record.display()
    )
    .into_bytes()
}

/// The unrejected entries of an archive, whose executable is `exe`.
fn good_entries(root: &str, exe: &[u8]) -> Vec<Entry> {
    let mut entries = vec![directory(&format!("{root}/"))];
    for name in COMMITTED {
        let data = if name == "component.toml" {
            DECLARATION.as_bytes()
        } else {
            b"text\n"
        };
        entries.push(file(&format!("{root}/{name}"), 0o644, data));
    }
    entries.push(file(&format!("{root}/winter-workspace"), 0o755, exe));
    entries
}

fn archive_bytes(entries: &[Entry], preset: u32) -> Vec<u8> {
    let mut builder =
        tar::Builder::new(XzWriter::new(Vec::new(), XzOptions::with_preset(preset)).unwrap());
    for entry in entries {
        let mut header = tar::Header::new_gnu();
        let name = entry.path.as_bytes();
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.set_entry_type(entry.kind);
        header.set_mode(entry.mode);
        header.set_size(entry.data.len() as u64);
        if let Some(to) = &entry.link {
            header.set_link_name(to).unwrap();
        }
        header.set_cksum();
        builder.append(&header, entry.data.as_slice()).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A scratch directory holding the staged package, the stand-in tools, and the parent of the run's own scratch.
struct Fixture {
    base: tempfile::TempDir,
    target: &'static str,
    host: &'static str,
    tag: &'static str,
    limits: Limits,
    deadline: Duration,
    /// The names of the tools the stand-in `PATH` lacks.
    without: Vec<&'static str>,
}

impl Fixture {
    fn new(target: &'static str) -> Self {
        let base = tempfile::tempdir().unwrap();
        for dir in ["staged", "bin", "scratch", "state"] {
            fs::create_dir(base.path().join(dir)).unwrap();
        }
        let fixture = Self {
            base,
            target,
            host: target,
            tag: TAG,
            limits: Limits::INSTALLER,
            deadline: Duration::from_secs(60),
            without: Vec::new(),
        };
        fixture.tools();
        fixture.package(&fixture.entries(&fixture.good_exe()), 0);
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.base.path().join(name)
    }

    fn root(&self) -> String {
        format!("winter-workspace-{}", self.target)
    }

    fn good_exe(&self) -> Vec<u8> {
        executable(
            &self.path("state/ran"),
            "0.1.0",
            "Commands: context, run",
            0,
        )
    }

    fn entries(&self, exe: &[u8]) -> Vec<Entry> {
        good_entries(&self.root(), exe)
    }

    /// Stages `entries` as the target's archive with both checksum files recorded from its bytes.
    fn package(&self, entries: &[Entry], preset: u32) {
        let bytes = archive_bytes(entries, preset);
        self.stage(&bytes);
    }

    fn stage(&self, bytes: &[u8]) {
        let name = format!("winter-workspace-{}.tar.xz", self.target);
        let digest = sha(bytes);
        let staged = self.path("staged");
        fs::write(staged.join(&name), bytes).unwrap();
        fs::write(
            staged.join(format!("{name}.sha256")),
            format!("{digest} *{name}\n"),
        )
        .unwrap();
        let mut aggregate = format!("{digest} *{name}\n");
        for other in [
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "aarch64-unknown-linux-musl",
        ] {
            if other != self.target {
                aggregate += &format!("{} *winter-workspace-{other}.tar.xz\n", "0".repeat(64));
            }
        }
        fs::write(staged.join("sha256.sum"), aggregate).unwrap();
    }

    /// The stand-in platform tools, each answering from a file under `state` a test may replace.
    fn tools(&self) {
        let bin = self.path("bin");
        let state = self.path("state");
        let state = state.display();
        for (file, text) in [
            (
                "readelf-d",
                "Dynamic section at offset 0x1 contains 0 entries:\n",
            ),
            ("readelf-l", "Program Headers:\n  LOAD\n"),
            (
                "otool",
                &format!("Load command 1\n      cmd LC_BUILD_VERSION\n    minos {MACOS_MINIMUM}\n"),
            ),
        ] {
            fs::write(self.path("state").join(file), text).unwrap();
        }
        script(
            &bin.join("readelf"),
            &format!(
                "case \"$1\" in -d) cat '{state}/readelf-d' ;; -l) cat '{state}/readelf-l' ;; esac"
            ),
        );
        script(
            &bin.join("docker"),
            &format!(
                "echo \"$8\" >> '{state}/images'\nfor fail in '{state}'/fail-*; do [ -e \"$fail\" ] && case \"$8\" in *\"${{fail##*/fail-}}\"*) echo boom >&2; exit 1 ;; esac; done\nexec env -i \"${{7%%:*}}/winter-workspace\" \"${{10}}\""
            ),
        );
        script(
            &bin.join("codesign"),
            &format!("[ ! -e '{state}/unsigned' ] || {{ echo 'not signed' >&2; exit 1; }}"),
        );
        script(&bin.join("otool"), &format!("cat '{state}/otool'"));
    }

    fn set_state(&self, name: &str, text: &str) {
        fs::write(self.path("state").join(name), text).unwrap();
    }

    fn ran(&self) -> bool {
        self.path("state/ran").exists()
    }

    fn judge(&self) -> Vec<Failure> {
        let path: OsString = std::env::join_paths(
            self.without
                .is_empty()
                .then(|| self.path("bin"))
                .into_iter()
                .chain(self.without.is_empty().then(|| PathBuf::from("/usr/bin"))),
        )
        .unwrap();
        let bin = if self.without.is_empty() {
            path
        } else {
            let thin = self.path("thin");
            fs::create_dir_all(&thin).unwrap();
            for entry in fs::read_dir(self.path("bin")).unwrap().flatten() {
                let name = entry.file_name();
                if !self.without.iter().any(|w| name == *w) {
                    let _ = std::os::unix::fs::symlink(entry.path(), thin.join(&name));
                }
            }
            thin.into()
        };
        let env = move |name: &str| (name == "PATH").then(|| bin.clone());
        let scratch = self.path("scratch");
        let host = Host {
            target: self.host,
            env: &env,
            limits: self.limits,
            scratch: &scratch,
            deadline: self.deadline,
        };
        smoke::judge(&self.path("staged"), self.target, self.tag, &host)
    }

    /// Judges and requires that the run left nothing under its scratch parent.
    fn judged(&self) -> Vec<Failure> {
        let failures = self.judge();
        let left: Vec<_> = fs::read_dir(self.path("scratch"))
            .unwrap()
            .flatten()
            .collect();
        assert!(left.is_empty(), "the run left {left:?}");
        failures
    }

    fn checks(&self) -> Vec<&'static str> {
        let mut checks: Vec<&str> = self.judged().iter().map(|f| f.check).collect();
        checks.dedup();
        checks
    }
}

fn only(fixture: &Fixture, check: &str) -> Vec<Failure> {
    let failures = fixture.judged();
    assert!(
        !failures.is_empty() && failures.iter().all(|f| f.check == check),
        "expected only {check} failures, got {failures:?}"
    );
    failures
}

/// A fault before the run: it names its check, and the executable never ran.
fn rejected(fixture: &Fixture, check: &str) -> Vec<Failure> {
    let failures = only(fixture, check);
    assert!(!fixture.ran(), "the executable ran");
    failures
}

/// What a fault does to the entries of an archive whose root directory is the second argument.
type Fault = Box<dyn Fn(&mut Vec<Entry>, &str)>;

fn detail(failures: &[Failure]) -> String {
    failures
        .iter()
        .map(|f| f.detail.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_good_linux_package_passes_and_runs_confined_in_both_images() {
    let fixture = Fixture::new(LINUX);

    assert_eq!(fixture.judged(), []);

    assert!(fixture.ran());
    let images = fs::read_to_string(fixture.path("state/images")).unwrap();
    for image in IMAGES {
        assert!(images.contains(image), "{image} did not run");
    }
    let dump = fs::read_to_string(fixture.path("state/ran.env")).unwrap();
    let names: Vec<&str> = dump
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(n, _)| n)
        .collect();
    for name in &names {
        assert!(
            ["PATH", "HOME", "TMPDIR", "PWD", "SHLVL", "_", "OLDPWD"].contains(name)
                || name.starts_with("XDG_"),
            "the child saw {name}"
        );
    }
    let home = dump.lines().find_map(|l| l.strip_prefix("HOME=")).unwrap();
    assert!(
        home.starts_with(fixture.path("scratch").to_str().unwrap()),
        "{home}"
    );
    let cwd = dump.lines().last().unwrap();
    assert!(
        cwd.starts_with(fixture.path("scratch").to_str().unwrap()),
        "{cwd}"
    );
}

#[test]
fn a_good_macos_package_passes_on_a_macos_host() {
    let fixture = Fixture::new(MACOS);

    assert_eq!(fixture.judged(), []);
    assert!(fixture.ran());
}

#[test]
fn the_failure_line_names_the_target_and_the_check() {
    let failure = Failure {
        check: "run",
        detail: "a\nb".into(),
    };

    assert_eq!(
        failure.line(LINUX),
        format!("release-smoke: {LINUX}: run: a\\nb")
    );
}

#[test]
fn input_that_is_not_a_release_tag_or_target_or_the_hosts_own_is_refused() {
    let mut fixture = Fixture::new(LINUX);
    fixture.tag = "v1.2";
    rejected(&fixture, "input");

    let mut fixture = Fixture::new(LINUX);
    fixture.host = MACOS;
    assert!(detail(&rejected(&fixture, "input")).contains("not x86_64-unknown-linux-musl"));

    let mut fixture = Fixture::new(LINUX);
    fixture.target = "x86_64-pc-windows-msvc";
    assert!(detail(&rejected(&fixture, "input")).contains("not a release target"));
}

#[test]
fn a_missing_staged_file_is_refused() {
    for missing in [
        "sha256.sum",
        "winter-workspace-x86_64-unknown-linux-musl.tar.xz.sha256",
        "winter-workspace-x86_64-unknown-linux-musl.tar.xz",
    ] {
        let fixture = Fixture::new(LINUX);
        fs::remove_file(fixture.path("staged").join(missing)).unwrap();

        assert!(detail(&rejected(&fixture, "input")).contains(missing));
    }
}

#[test]
fn a_digest_that_differs_from_a_checksum_file_fails_checksum() {
    let fixture = Fixture::new(LINUX);
    let sidecar = fixture.path("staged/winter-workspace-x86_64-unknown-linux-musl.tar.xz.sha256");
    fs::write(&sidecar, format!("{} *x\n", "f".repeat(64))).unwrap();
    assert!(detail(&rejected(&fixture, "checksum")).contains("sha256 says"));

    let fixture = Fixture::new(LINUX);
    let aggregate = fixture.path("staged/sha256.sum");
    let text = fs::read_to_string(&aggregate).unwrap();
    fs::write(&aggregate, text.replacen(&text[..64], &"e".repeat(64), 1)).unwrap();
    assert!(detail(&rejected(&fixture, "checksum")).contains("sha256.sum says"));
}

#[test]
fn a_sidecar_that_names_another_archive_or_holds_more_than_one_line_fails_checksum() {
    for (text, needle) in [
        (
            "{DIGEST} *other.tar.xz\n".to_owned(),
            "names `other.tar.xz`",
        ),
        ("{DIGEST} *{NAME}\n{DIGEST} *y\n".to_owned(), "2 lines"),
    ] {
        let fixture = Fixture::new(LINUX);
        let name = "winter-workspace-x86_64-unknown-linux-musl.tar.xz";
        let sidecar = fixture.path("staged").join(format!("{name}.sha256"));
        let digest = fs::read_to_string(&sidecar).unwrap()[..64].to_owned();
        fs::write(
            &sidecar,
            text.replace("{DIGEST}", &digest).replace("{NAME}", name),
        )
        .unwrap();

        assert!(
            detail(&rejected(&fixture, "checksum")).contains(needle),
            "{needle}"
        );
    }
}

#[test]
fn an_aggregate_without_the_targets_line_or_with_two_fails_despite_a_valid_sidecar() {
    let fixture = Fixture::new(LINUX);
    let aggregate = fixture.path("staged/sha256.sum");
    let text = fs::read_to_string(&aggregate).unwrap();
    let others: String = text.lines().skip(1).map(|l| format!("{l}\n")).collect();
    fs::write(&aggregate, others).unwrap();
    rejected(&fixture, "checksum");

    let fixture = Fixture::new(LINUX);
    let first = fs::read_to_string(&aggregate).unwrap();
    let line = first.lines().next().unwrap().to_owned();
    let doubled = fixture.path("staged/sha256.sum");
    fs::write(&doubled, format!("{line}\n{line}\n")).unwrap();
    rejected(&fixture, "checksum");
}

#[test]
fn an_archive_that_is_not_an_xz_stream_fails_archive() {
    let fixture = Fixture::new(LINUX);
    fixture.stage(b"not an archive");
    rejected(&fixture, "archive");

    let fixture = Fixture::new(LINUX);
    let mut bytes = archive_bytes(&fixture.entries(&fixture.good_exe()), 0);
    bytes.truncate(bytes.len() - 20);
    fixture.stage(&bytes);
    rejected(&fixture, "archive");
}

#[test]
fn an_unsafe_or_wrong_entry_fails_archive_without_running_anything() {
    let exe = |fixture: &Fixture| fixture.good_exe();
    let faults: Vec<(&str, Fault)> = vec![
        (
            "symbolic link",
            Box::new(|e, r| {
                e.push(link(
                    &format!("{r}/LICENSE.link"),
                    tar::EntryType::Symlink,
                    "/etc/passwd",
                ))
            }),
        ),
        (
            "hard link",
            Box::new(|e, r| e.push(link(&format!("{r}/h"), tar::EntryType::Link, "LICENSE"))),
        ),
        (
            "fifo",
            Box::new(|e, r| {
                e.push(Entry {
                    kind: tar::EntryType::Fifo,
                    ..file(&format!("{r}/f"), 0o644, b"")
                })
            }),
        ),
        (
            "not inside",
            Box::new(|e, _| e.push(file("/etc/passwd", 0o644, b"x"))),
        ),
        (
            "not inside",
            Box::new(|e, r| e.push(file(&format!("{r}/../escape"), 0o644, b"x"))),
        ),
        (
            "not inside",
            Box::new(|e, _| e.push(file("other-root/LICENSE", 0o644, b"x"))),
        ),
        (
            "2 times",
            Box::new(|e, r| e.push(file(&format!("{r}/LICENSE"), 0o644, b"again"))),
        ),
        (
            "extra entry",
            Box::new(|e, r| e.push(file(&format!("{r}/EXTRA"), 0o644, b"x"))),
        ),
        (
            "extra entry",
            Box::new(|e, r| e.push(file(&format!("{r}/sub/LICENSE"), 0o644, b"x"))),
        ),
        (
            "only",
            Box::new(|e, r| e.push(directory(&format!("{r}/sub/")))),
        ),
        (
            "omits LICENSE",
            Box::new(|e, r| e.retain(|x| x.path != format!("{r}/LICENSE"))),
        ),
        (
            "execute bit",
            Box::new(|e, r| {
                e.iter_mut()
                    .filter(|x| x.path == format!("{r}/winter-workspace"))
                    .for_each(|x| x.mode = 0o644)
            }),
        ),
        (
            "handoff 1",
            Box::new(|e, r| {
                e.iter_mut()
                    .filter(|x| x.path == format!("{r}/component.toml"))
                    .for_each(|x| {
                        x.data = b"handoff = 2\nexecutable = \"winter-workspace\"\n".to_vec()
                    })
            }),
        ),
        (
            "handoff 1",
            Box::new(|e, r| {
                e.iter_mut()
                    .filter(|x| x.path == format!("{r}/component.toml"))
                    .for_each(|x| {
                        x.data =
                            b"handoff = 1\nexecutable = \"winter-workspace\"\nextra = 1\n".to_vec()
                    })
            }),
        ),
        (
            "2 times",
            Box::new(|e, r| e.push(directory(&format!("{r}/")))),
        ),
    ];
    for (needle, fault) in faults {
        let fixture = Fixture::new(LINUX);
        let mut entries = fixture.entries(&exe(&fixture));
        fault(&mut entries, &fixture.root());
        fixture.package(&entries, 0);

        let found = detail(&rejected(&fixture, "archive"));

        assert!(found.contains(needle), "{needle}: {found}");
        assert!(found.contains("") && !found.is_empty());
    }
}

#[test]
fn each_installer_limit_is_reached_at_a_small_size() {
    let big = |fixture: &Fixture| {
        let mut entries = fixture.entries(&fixture.good_exe());
        entries.push(file(
            &format!("{}/CHANGELOG.md", fixture.root()),
            0o644,
            &vec![b'a'; 200_000],
        ));
        entries.retain(|e| !(e.path.ends_with("CHANGELOG.md") && e.data == b"text\n"));
        entries
    };

    let mut fixture = Fixture::new(LINUX);
    fixture.package(&big(&fixture), 0);
    fixture.limits.decoded = 100_000;
    assert!(detail(&rejected(&fixture, "archive")).contains("more than 100000 bytes"));

    let mut fixture = Fixture::new(LINUX);
    let noise: Vec<u8> = (0..200_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let mut entries = fixture.entries(&fixture.good_exe());
    entries.retain(|e| !e.path.ends_with("CHANGELOG.md"));
    entries.push(file(
        &format!("{}/CHANGELOG.md", fixture.root()),
        0o644,
        &noise,
    ));
    fixture.package(&entries, 0);
    fixture.limits.archive = 1_000;
    assert!(detail(&rejected(&fixture, "archive")).contains("larger than 1000 bytes"));

    let mut fixture = Fixture::new(LINUX);
    fixture.limits.sidecar = 10;
    assert!(detail(&rejected(&fixture, "archive")).contains(".sha256 is larger than 10 bytes"));

    let mut fixture = Fixture::new(LINUX);
    let mut entries = fixture.entries(&fixture.good_exe());
    for e in &mut entries {
        if e.path.ends_with("component.toml") {
            e.data = format!("{DECLARATION}# {}\n", "x".repeat(5_000)).into_bytes();
        }
    }
    fixture.package(&entries, 0);
    fixture.limits.declaration = 1_000;
    assert!(
        detail(&rejected(&fixture, "archive")).contains("component.toml is larger than 1000 bytes")
    );

    let mut fixture = Fixture::new(LINUX);
    fixture.package(&fixture.entries(&fixture.good_exe()), 9);
    fixture.limits.decoder_memory = 1 << 20;
    only(&fixture, "archive");
    assert!(!fixture.ran());
}

#[test]
fn a_package_within_every_limit_at_the_edge_passes() {
    let mut fixture = Fixture::new(LINUX);
    let size =
        fs::metadata(fixture.path("staged/winter-workspace-x86_64-unknown-linux-musl.tar.xz"))
            .unwrap()
            .len();
    fixture.limits.archive = size;
    fixture.limits.declaration = DECLARATION.len() as u64;
    fixture.limits.sidecar = fs::metadata(
        fixture.path("staged/winter-workspace-x86_64-unknown-linux-musl.tar.xz.sha256"),
    )
    .unwrap()
    .len();

    assert_eq!(fixture.judged(), []);
}

#[test]
fn a_run_fault_fails_run_alone() {
    for (needle, version, help, exit) in [
        ("printed", "9.9.9", "context", 0),
        ("does not list context", "0.1.0", "Commands: run", 0),
    ] {
        let fixture = Fixture::new(LINUX);
        let exe = executable(&fixture.path("state/ran"), version, help, exit);
        fixture.package(&fixture.entries(&exe), 0);

        let found = detail(&only(&fixture, "run"));

        assert!(found.contains(needle), "{needle}: {found}");
    }
}

#[test]
fn an_executable_that_fails_fails_run_and_the_containers() {
    let fixture = Fixture::new(LINUX);
    let exe = executable(&fixture.path("state/ran"), "0.1.0", "context", 1);
    fixture.package(&fixture.entries(&exe), 0);

    let checks = fixture.checks();

    assert_eq!(checks, ["run", "linux"]);
}

#[test]
fn a_tag_that_is_not_the_packaged_version_fails_run() {
    let mut fixture = Fixture::new(LINUX);
    fixture.tag = "v9.9.9";

    assert!(detail(&only(&fixture, "run")).contains("expected \"winter-workspace 9.9.9\""));
}

#[test]
fn a_hanging_executable_fails_run_at_the_deadline() {
    let mut fixture = Fixture::new(LINUX);
    fixture.deadline = Duration::from_secs(1);
    fixture.package(&fixture.entries(b"#!/bin/sh\nsleep 30\n"), 0);

    let failures = fixture.judged();

    assert!(
        failures
            .iter()
            .any(|f| f.check == "run" && f.detail.contains("killed after"))
    );
}

#[test]
fn a_dynamic_executable_fails_linux_alone() {
    let fixture = Fixture::new(LINUX);
    fixture.set_state(
        "readelf-d",
        " 0x0000000000000001 (NEEDED)  Shared library: [libc.so.6]\n",
    );
    assert!(detail(&only(&fixture, "linux")).contains("dynamically linked"));

    let fixture = Fixture::new(LINUX);
    fixture.set_state("readelf-l", "  INTERP  0x0\n");
    assert!(detail(&only(&fixture, "linux")).contains("dynamic loader"));
}

#[test]
fn a_container_that_cannot_run_the_executable_fails_linux_and_names_its_image() {
    let fixture = Fixture::new(LINUX);
    fixture.set_state("fail-debian", "");

    let found = detail(&only(&fixture, "linux"));

    assert!(
        found.contains(IMAGES[1]) && !found.contains(IMAGES[0]),
        "{found}"
    );
}

#[test]
fn a_missing_platform_tool_fails_its_own_check() {
    let mut fixture = Fixture::new(LINUX);
    fixture.without = vec!["readelf"];
    assert!(detail(&only(&fixture, "linux")).contains("cannot find readelf"));

    let mut fixture = Fixture::new(MACOS);
    fixture.without = vec!["codesign"];
    assert!(detail(&only(&fixture, "macos")).contains("cannot find codesign"));
}

#[test]
fn macos_faults_fail_macos_alone() {
    let fixture = Fixture::new(MACOS);
    fixture.set_state("unsigned", "");
    assert!(detail(&only(&fixture, "macos")).contains("codesign -v failed"));

    let fixture = Fixture::new(MACOS);
    fixture.set_state("otool", "    minos 14.0\n");
    assert!(detail(&only(&fixture, "macos")).contains("14.0, not 15.0"));

    let fixture = Fixture::new(MACOS);
    fixture.set_state("otool", "Load command 1\n");
    assert!(detail(&only(&fixture, "macos")).contains("no minimum OS version"));
}

#[test]
fn a_run_fault_and_a_platform_fault_are_both_reported() {
    let mut fixture = Fixture::new(LINUX);
    fixture.tag = "v9.9.9";
    fixture.set_state("readelf-l", "INTERP\n");

    assert_eq!(fixture.checks(), ["run", "linux"]);
}

#[test]
fn the_minimum_is_the_one_the_build_configuration_forces() {
    let config =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cargo/config.toml"))
            .unwrap();
    let config: toml::Table = config.parse().unwrap();

    assert_eq!(
        config["env"]["MACOSX_DEPLOYMENT_TARGET"]["value"].as_str(),
        Some(MACOS_MINIMUM)
    );
}

#[test]
fn the_workflow_is_four_native_read_only_jobs_that_fetch_both_artifact_sets() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = fs::read_to_string(root.join(".github/workflows/release-smoke.yml")).unwrap();

    assert!(text.contains("\non:\n  workflow_call:\n"));
    for absent in [
        "push:",
        "pull_request",
        "workflow_dispatch",
        "secrets",
        "qemu",
        "setup-",
    ] {
        assert!(!text.to_ascii_lowercase().contains(absent), "{absent}");
    }
    assert!(text.contains("permissions:\n  contents: read\n\njobs:"));
    let matrix: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- target: "))
        .zip(
            text.lines()
                .filter_map(|l| l.trim().strip_prefix("runner: ")),
        )
        .collect();
    assert_eq!(
        matrix,
        [
            ("x86_64-unknown-linux-musl", "ubuntu-24.04"),
            ("aarch64-unknown-linux-musl", "ubuntu-24.04-arm"),
            ("aarch64-apple-darwin", "macos-15"),
            ("x86_64-apple-darwin", "macos-15-intel"),
        ]
    );
    let config = fs::read_to_string(root.join("dist-workspace.toml")).unwrap();
    for (target, _) in &matrix {
        assert!(config.contains(target), "{target}");
    }
    for artifact in [
        "artifacts-build-local-${{ matrix.target }}",
        "artifacts-build-global",
    ] {
        assert!(
            text.contains(&format!(
                "          name: {artifact}\n          path: staged\n"
            )),
            "{artifact}"
        );
    }
    assert!(text.contains("      - run: cargo dev release smoke staged \"$TARGET\" \"$TAG\"\n        env:\n          TARGET: ${{ matrix.target }}\n          TAG: ${{ github.ref_name }}\n"));
    assert!(text.contains("runs-on: ${{ matrix.runner }}"));
    assert!(text.contains("fail-fast: false"));
}

#[test]
fn the_ci_dist_job_runs_the_smoke_after_the_build() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = fs::read_to_string(root.join(".github/workflows/check.yml")).unwrap();

    assert!(
        text.contains("      - run: cargo dev dist build\n      - run: cargo dev dist smoke\n")
    );
}
