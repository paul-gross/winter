# Development

How to set up a checkout, which commands verify a change, and how to read what they print. Every command runs from the
repository root.

## Bootstrap

`rust-toolchain.toml` pins one Rust release with rustfmt and Clippy; `rustup toolchain install` in the checkout installs
it. The build also needs a C compiler, such as `gcc`, because the trace exporter's TLS stack builds `aws-lc-sys` from C
and assembly sources. A release build for a musl target, which `cargo dev dist build` runs on Linux, compiles that C
code with `musl-gcc` instead (`musl-tools` on Debian and Ubuntu); the gates and `cargo dev dist check` do not need it.
The gates need Git 2.45 or newer: some `env reset` tests use `--no-lazy-fetch` and reftable repositories.

Fetch the dependencies once per checkout, and again whenever `Cargo.lock` changes:

```bash
cargo fetch --locked
```

Only the toolchain install, this fetch, the [release tool bootstrap](#third-party-notices), the
[release tag check](#release-tag-check), the [published release check](#published-release-check), the
[package smoke](#package-smoke)'s image pulls, the [clean install check](#clean-install-check) and the
[release page edit](#release-page) use the network. The gates run offline.

## The gates

[AGENTS.md](../../AGENTS.md) says when each gate is required:

```bash
cargo dev gate slice
cargo dev gate full
```

`cargo dev` is a Cargo alias, in `.cargo/config.toml`, for the development driver in `crates/dev/`. A gate runs its
steps in order, each as one Cargo process:

| Step        | Gate        | What it runs                                                                   |
| ----------- | ----------- | ------------------------------------------------------------------------------ |
| `fmt`       | slice, full | rustfmt in check mode over the whole workspace                                 |
| `clippy`    | slice, full | Clippy over every package, target, and feature, with every warning denied      |
| `test`      | slice, full | The tests of every package, except the scenarios target                        |
| `scenarios` | full        | The recorded scenarios, as [scenarios.md](../verification/scenarios.md) has it |

Every step runs even when an earlier one failed, so one run reports everything that is wrong. A step that runs past 15
minutes has its process group killed and fails. A gate changes no tracked file and uses no network. CI,
`.github/workflows/check.yml`, runs the bootstrap, full gate and read-only [change note check](../../changes/README.md)
on pushes and pull requests. A separate job runs the [notices check](#third-party-notices), and another the
[release assets](#release-assets). A pull-request-only job runs `cargo dev notes owed "$BASE" "$HEAD"` over the full
history; a push has no range, so it validates the tree alone. To check notes locally:

```bash
cargo dev notes check
```

`cargo dev notes cut X.Y.Z` assembles a release's notes, as the [change note guide](../../changes/README.md) describes.

## Formatting

```bash
cargo dev fmt
```

Run it when the `fmt` step fails, then run the gate again. Use it instead of `cargo fmt`, which follows `mod`
declarations and so misses the command files, which only generated code declares, and the build-script sources under
`crates/core/build/`.

## Reading a gate's output

Each step's output passes through unchanged. The driver adds one summary line, last on stderr:

| Summary                                  | Exit | Meaning                                                |
| ---------------------------------------- | ---- | ------------------------------------------------------ |
| `gate <name>: ok`                        | 0    | Every step passed.                                     |
| `gate <name>: failed: <step>[, <step>…]` | 1    | The named steps failed, timed out, or could not start. |
| A usage line, with no summary            | 2    | The arguments name no driver command.                  |

Take the step names from the summary and find each step's own output above it. A step that timed out or could not start
has a driver line beginning with the step's name. An interrupt kills the running step, fails it, and ends the run with
exit 1 without starting the rest.

## Narrower runs

While working on one thing, run less than a gate. [The verifiability matrix](../verification/matrix.md) has the command
for each tier, and [testing.md](../standards/testing.md) says how one test file runs alone, as here:

```bash
cargo test -p winter-workspace-core --test root
```

One scenario, or the scenarios of one command, replay with a filter:

```bash
cargo scenarios repo-remove
```

## Third-party notices

`THIRD-PARTY-NOTICES.md` lists the licenses of the crates compiled into the production `winter-workspace` on any release
target: normal dependencies of the binary's default features, without workspace packages, build dependencies, or test
tools. `about.toml` selects that graph and the license families it accepts; `about.hbs` is the template. The file is
generated; never edit it by hand, and `dprint` and `rumdl` skip it.

The renderer is a pinned `cargo-about`, which the gates never need. The release tools are this one and the pinned
`cargo-dist`, installed as `.tools/bin/dist`; one bootstrap installs both, once per checkout, and again whenever
`dev-tools.env` changes. It needs `curl`, `tar` and `xz`:

```bash
./scripts/bootstrap-tools.sh
```

It downloads each prebuilt release for the host into `.tools/bin` and checks the archive against the SHA-256 digest
`dev-tools.env` pins before unpacking or running anything; a mismatch fails with nothing installed. It is the only step
here that uses the network. To change a pin, update that tool's version and every target's digest together; for
`cargo-dist`, also set `cargo-dist-version` in `dist-workspace.toml` to the same version and
[regenerate the release workflow](#release-workflow). The `WINTER_` pins name the launcher of the
[clean install check](#clean-install-check); the bootstrap does not install it.

When a change touches `Cargo.lock`, `about.toml`, or `about.hbs`, rewrite the file and commit it:

```bash
cargo dev notices
```

It renders offline from the locked graph and replaces the file only when the render succeeds; on the same lockfile it
leaves the file unchanged. CI's `notices` job runs the check, which changes no file:

```bash
cargo dev notices check
```

The check first renders a built-in dependency fixture through the checkout's configuration and fails unless the output
lists its musl-only production dependency and omits its private member and its test-only dependency, and unless two
renders agree. It then fails when the committed file differs from a fresh rendering. Each failure is a line beginning
`notices check:`, and the last line is `notices check: ok` or `notices check: failed`. A renderer that is missing or not
the pinned one fails both commands with a pointer to the bootstrap.

## Release workflow

`.github/workflows/release.yml` starts on a pushed release tag and on nothing else. `cargo-dist` generates it from
`dist-workspace.toml`; never edit it by hand. After a change to that file, to the `cargo-dist` pin or to the package's
repository URL, regenerate it and commit both:

```bash
.tools/bin/dist generate
```

The jobs run in this order. Each custom job is the local workflow of its name.

| Stage         | Jobs                                                      | A failure                                                |
| ------------- | --------------------------------------------------------- | -------------------------------------------------------- |
| Plan          | `plan`, `release-check-plan`                              | Builds and publishes nothing.                            |
| Build         | `build-local-artifacts`, `build-global-artifacts`         | Publishes nothing.                                       |
| Host          | `host`                                                    | Publishes nothing.                                       |
| Publish       | `release-check`, `release-smoke`, `release-formula`       | Publishes nothing.                                       |
| Announce      | `announce`: attests every asset, then creates the release | Never move the tag; see the published state first.       |
| Post-announce | `release-verify`, `release-body`                          | The release stays published and the run is unsuccessful. |

GitHub skips every later job of a failed one unless the job's condition calls `always()`. `host` and `announce` do call
it and accept skipped jobs, so a failed `release-check-plan` would skip `release-check` and still be announced. It
therefore first uploads `release-check-plan-dist-manifest.json` with text that is not JSON, on which `dist host` fails,
and replaces it with `{}` only after its checks passed. A runner that fails before that first upload is not covered.

Before a maintainer tags a commit, the `dist` job of `check.yml` must have succeeded for that exact commit in the
repository that will receive the tag, a fork included. Its `cargo dev dist check` compares the workflow with its inputs
and plans the version to be tagged. A missing, skipped or failed run, or any later change to the commit, means no tag.

## Release tag check

```bash
cargo dev release check v0.1.0-rc.1
```

This decides whether a pushed tag may be released from the repository that received it.
`.github/workflows/release-check-plan.yml` and `.github/workflows/release-check.yml` run it before any build and again
before publication. It reads the push event from the variables GitHub Actions sets, so it fails outside a workflow. It
also asks GitHub for the repository's releases, and for a stable tag its release runs, through `gh`, which needs
`GH_TOKEN` with `actions: read`. A stable tag also needs every tag and its history in the checkout, hence the workflows'
`fetch-depth: 0`. Each failure is a line `release-check: <check>: <detail>`:

| Check            | Requires                                                                                                                    |
| ---------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `tag-format`     | `vX.Y.Z` or `vX.Y.Z-rc.N`.                                                                                                  |
| `repository`     | `c5xlabs/winter-workspace` as a non-fork, or a candidate on a public fork; the package's repository URL names the same one. |
| `version-agrees` | The workspace and every package have the tag's version.                                                                     |
| `notes-present`  | `CHANGELOG.md` has a filled `## X.Y.Z` section and `changes/unreleased/` holds nothing.                                     |
| `promotion`      | Nothing of a candidate. A stable tag promotes its latest candidate, as below.                                               |
| `not-published`  | The repository has no release of the tag, and GitHub answered the lookup.                                                   |
| `required-jobs`  | `dist-workspace.toml` lists every release job and no `homebrew` job, which would write the live tap.                        |

The latest candidate of `vX.Y.Z` is the `vX.Y.Z-rc.N` with the highest N among the official repository's tags and
releases, even when it failed. `promotion` requires:

- its release to be a published prerelease;
- at least one `release.yml` run for its tag, and every such run to be a success at the commit the tag peels to;
- the stable tree to equal its tree, modes included, except `[workspace.package]` `version` in `Cargo.toml` and the
  versions of the workspace's own packages in `Cargo.lock`.

When any of these fails, cut a new candidate. Only a failed lookup, or a candidate run still in progress, is worth a
rerun.

## Published release check

```bash
cargo dev release verify v0.1.0-rc.1
```

This judges a release once GitHub has published it, from inside the workflow run that announced it. It accepts the same
tag pushes and repositories as the [release tag check](#release-tag-check), stable tags of the official repository
included, and also reads `GITHUB_SHA` and `GITHUB_RUN_ID`. It needs `curl` for the public downloads, and `gh` with
`GH_TOKEN` for the asset list and the attestations.

On success it writes one JSON object to stdout, mapping each target to the SHA-256 digest of its archive. On any failure
stdout stays empty and the exit is 1. Each failure is one line beginning `release-verify: <check>:`. A check of the
table below then gives `<repository> <tag>: <asset>: <detail>`, with `release` as the asset when the lookup itself
failed; `announcement` gives `<tag>: <detail>`, since no repository is accepted yet. A `scratch` or `result` line means
the command could not write its temporary files or its digests.

| Check          | Requires                                                                                                                                                       |
| -------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `announcement` | A tag push that may publish, with its commit and run.                                                                                                          |
| `inventory`    | GitHub's complete list of uploads is exactly the expected set: an archive and `.sha256` per target, `sha256.sum`, `winter-workspace.rb`, `dist-manifest.json`. |
| `manifest`     | `dist-manifest.json` lists exactly the same set without itself.                                                                                                |
| `download`     | Every expected asset downloads from its public URL.                                                                                                            |
| `checksum`     | Each archive's digest is the one in its `.sha256` file and in `sha256.sum`.                                                                                    |
| `formula`      | `winter-workspace.rb` names each archive of this repository and tag once, with its digest.                                                                     |
| `attestation`  | Every asset, the manifest included, has a verified attestation by `release.yml` for this repository, tag, commit and run.                                      |

It only reads. A release that fails stays as published: never overwrite its assets or move its tag; cut a new candidate.

## Clean install check

`scripts/release-verify-install.sh <target> <tag> <archive-sha256>` installs one target of a published release as a user
would. Only `.github/workflows/release-verify.yml` runs it, on one native runner per target, with the digest the
[published release check](#published-release-check) gave for that target; when that check fails, no target installs. It
downloads the `winter` launcher that `dev-tools.env` pins and the target's archive, and fails unless the first has its
pinned digest and the second the verified one, before it unpacks or runs either. Then it runs
`scripts/release-install.sh`, as a rehearsal for any repository but the official one, and adds the record or the failure
to the run summary. Its own failures are one line, `release-verify: install: <repository> <tag>: <target>: <detail>`.

To change the launcher, set `WINTER_VERSION` and all four `WINTER_SHA256_` digests together, to a released `winter` that
installs exact versions from a fork. Compare each digest with the `.sha256` file of that release.

## Release page

```bash
cargo dev release body v0.1.0-rc.1
```

This edits a published release, so only `.github/workflows/release-body.yml` runs it, after the announcement. cargo-dist
puts a Homebrew hint for an unpublished tap on the page. The command replaces that hint with `winter install workspace
<version>`, or on a fork with the steps that rehearse the candidate from that fork, and changes nothing else. It accepts
the tags and repositories that `release check` accepts, edits only the release in the repository that received the tag,
and writes nothing when the instructions are already there. A failure is one line, `release-body: <step>: <detail>`:

| Step           | Failed because                                                                                                    |
| -------------- | ----------------------------------------------------------------------------------------------------------------- |
| `tag-format`   | The tag is not `vX.Y.Z` or `vX.Y.Z-rc.N`.                                                                         |
| `repository`   | The repository may not publish this tag.                                                                          |
| `read`         | GitHub did not answer with the release. Rerun the job.                                                            |
| `instructions` | The page has neither a complete hint nor these instructions, as when a new cargo-dist words the hint differently. |
| `write`        | GitHub refused the edit. Rerun the job.                                                                           |

## Formula check

`scripts/release-formula.sh <assets-directory> <tag>` proves the generated Homebrew formula before anything is
published. Only `.github/workflows/release-formula.yml` runs it, on one native runner per target. It changes the
Homebrew installation on `PATH`, so it refuses to run outside GitHub Actions or where `winter-workspace` is already
installed. The directory holds the staged `winter-workspace.rb` and all four archives. The formula is judged as
generated, then copied into a throwaway tap with its URLs pointed at those files and its checksums unchanged. The last
line of a failure on stderr is `release-formula: <repository> <tag>: <step>: <detail>`:

| Step        | Failed because                                                                                                         |
| ----------- | ---------------------------------------------------------------------------------------------------------------------- |
| `refused`   | This is not a disposable runner, or the package is already installed.                                                  |
| `arguments` | The tag, `GITHUB_REPOSITORY` or the directory is not usable.                                                           |
| `scratch`   | The temporary homes cannot be made.                                                                                    |
| `staged`    | The formula or a target's archive is missing.                                                                          |
| `formula`   | It does not name each archive of this repository and tag once, with the digest of the staged file, or it names others. |
| `homebrew`  | `brew` is missing or does not answer.                                                                                  |
| `tap`       | The throwaway tap cannot be made.                                                                                      |
| `install`   | The fixture 0.0.1 in `scripts/release-formula-fixture/` does not install or run.                                       |
| `upgrade`   | Homebrew does not upgrade the fixture to the release.                                                                  |
| `help`      | `--help` fails or lists no `context`.                                                                                  |
| `version`   | `--version` is not the tag's version.                                                                                  |
| `uninstall` | Homebrew fails to uninstall, or the executable remains.                                                                |
| `marker`    | The launcher's version cache, which Homebrew must not touch, lost its marker or gained a file.                         |
| `untap`     | The throwaway tap cannot be removed.                                                                                   |

## Release assets

`dist-workspace.toml` configures the pinned `cargo-dist` for the four release targets, the Homebrew formula and the
[release workflow](#release-workflow). `cargo-dist` warns that the Homebrew publish job is disabled; that is expected.
The release build forces `MACOSX_DEPLOYMENT_TARGET` to 15.0 and compiles musl C code with `musl-gcc`, both through
`.cargo/config.toml`; `crates/cli/build.rs` ad-hoc signs the x86_64 macOS executable, because `cargo-dist` sets
`RUSTFLAGS`, which replaces any configured `rustflags`.

```bash
cargo dev dist check
cargo dev dist build
```

`check` first fails when `.github/workflows/release.yml` is not what the tool generates. It then plans the current
version, and a candidate (`X.Y.Z-rc.1`) and a stable (`X.Y.Z`) version of it, in a scratch copy of the manifests. It
compiles nothing and leaves the checkout unchanged. It fails unless each plan publishes prereleases and lists exactly
the four archives with their sidecars, `sha256.sum` and `winter-workspace.rb`, each archive lists its six files once,
and the prerelease flag matches the tag. Last, it requires `dist host` to fail on the marker of a failed plan check and
to pass on a cleared one. `build` builds the host's release target and leaves the archive, its sidecar, `sha256.sum`,
the formula and `dist-manifest.json` in `target/distrib/`. It fails unless the archive has one root holding exactly the
six regular files, an executable `winter-workspace`, and the other five byte-identical to the committed files. Each
command ends with `<command>: ok` or `<command>: failed`, and fails with a pointer to the bootstrap when `cargo-dist` is
missing or not the pinned one. CI's `dist` job installs `musl-tools`, bootstraps the tools and runs both commands and
then `cargo dev dist smoke`, with read-only permissions and no secret.

## Package smoke

```bash
cargo dev release smoke <dir> <target> <tag>
cargo dev dist smoke
```

Judges one target's staged package as the launcher's installer would, then runs it natively. `<dir>` holds the target's
archive and its `.sha256`, and `sha256.sum`; the host must be that target, since an emulated run would show nothing
about it. `dist smoke` is the same check on `target/distrib`, the host's target and `v<workspace version>`, and needs a
finished `dist build`. `.github/workflows/release-smoke.yml` runs the first on the four release targets, each on a
native runner, as a publish job of the release workflow. Each failure is one line, `release-smoke: <target>: <check>:
<detail>`, and the command exits 1.

| Check      | Fails when                                                                                                                                                                       |
| ---------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `input`    | The tag is not a release tag, the target is not a release target or not the host's own, or one of the three staged files is missing.                                             |
| `checksum` | The archive's digest differs from the sidecar or from the target's one line in `sha256.sum`; no line and two lines both fail.                                                    |
| `archive`  | An installer bound (512 MiB compressed, 1 GiB decoded, 256 MiB decoder memory, 4 KiB sidecar, 1 MiB declaration), an entry kind, path, member, mode or the declaration is wrong. |
| `run`      | `--help` fails or does not list `context`, or `--version` does not print exactly `winter-workspace <version>`.                                                                   |
| `linux`    | `readelf` shows a `NEEDED` entry or an `INTERP` header, or help or version fails in either pinned container.                                                                     |
| `macos`    | `codesign -v` fails, or the minimum OS is absent or not 15.0.                                                                                                                    |

The stages stop in order: `input` and `checksum`, then `archive`, read to the end with nothing written, and only then
the extraction and the runs. A stage reports all its own failures. The executable runs in a cleared environment with
disposable homes under a temporary directory that is removed on every exit; containers get a read-only mount and no
network. Docker pulls the two pinned images on first use, the only network use of the command. The tools are `readelf`
and Docker on Linux and `codesign` and `otool` on macOS, found through `PATH`.

## Running the built binary

A build writes `target/debug/winter-workspace`, and a release build `target/release/winter-workspace`. Where and how it
may be started is a standing rule of [AGENTS.md](../../AGENTS.md). The packaged binary of `cargo dev dist build` is the
same binary: it runs only from a disposable directory outside any real workspace, and release tests install only into
the isolated CI tap or temporary launcher homes.

## Markdown

`dprint.json` and `.rumdl.toml` configure Markdown formatting and lint for editors and hand-run tools. No gate runs
either, so the gates need nothing beyond the pinned toolchain.
