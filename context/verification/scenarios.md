# Recorded scenarios

A recorded scenario is a golden end-to-end test of the CLI: a fixture, the steps run in it, and a record of what
`winter-workspace` did. Replay builds the same fixture, runs the steps with the Cargo-built binary, and compares the
result to the record. Each scenario runs in its own isolated tree, as [test-support.md](../architecture/test-support.md)
describes.

Only `cargo dev bless` writes a record. A record is what the binary does, so a changed record is a change of behaviour:
review the diff of `record/` like code.

## On disk

```text
scenarios/
  <command>/              the command path joined by "-": env-index/, repo-remove/
    <name>/               the id is <command>/<name>; both match [a-z0-9][a-z0-9-]*
      scenario.toml       fixture, steps, comparison rules
      files/              optional; copied into the workspace, <ROOT>/workspace
      dirty/              optional; copied into <ROOT>/workspace after the fixture's git steps, left uncommitted
      record/             written by cargo dev bless only
        meta.toml
        steps/<nn>/       exit-code, stdout, stderr, stdout.json, before/ and after/ snapshots, calls/<nnn>.json
```

The root holds only command directories, and a command directory holds only scenario directories, at least one. Anything
else is malformed and fails replay.

`<ROOT>` stands for the root of the tree in everything stored, so a record does not depend on where it was made. A file
in `files/` or `dirty/` is copied byte for byte except that each `<ROOT>` becomes the tree's root; it may hold bytes
that are not UTF-8, written with a byte tool (`printf '\377\376\n'`). The workspace's `.winter/config.toml` comes from
`files/`.

## scenario.toml

The smallest description is a summary and one step:

```toml
summary = "one sentence: the behaviour this scenario pins"

[[step]]
args = ["env", "index", "two", "--json"]
stdout = "json"
```

A key the format does not define is an error. `crates/test-support/src/scenario/model.rs` owns the schema; the tables
are:

| Table                                             | Holds                                                                  |
| ------------------------------------------------- | ---------------------------------------------------------------------- |
| top level                                         | `summary`, `needs`, and the tables below                               |
| `[fixture]`                                       | `workspace_git`, `gitignore`, `read_only`                              |
| `[[fixture.remote]]`, `[[fixture.remote.commit]]` | bare repositories at `<ROOT>/remotes/<name>.git` and their commits     |
| `[[fixture.checkout]]`, `[[fixture.worktree]]`    | clones of a remote and worktrees of a checkout                         |
| `[[fixture.git]]`                                 | a raw git call, after everything above                                 |
| `[[step]]`                                        | `args`, `cwd`, `stdin`, `stdout`, `env`                                |
| `[compare]`                                       | `message_text`, `git_config_ignore`                                    |
| `[[compare.fan_out]]`                             | JSON event `types` whose order across `key` partitions is not compared |
| `[[compare.file]]`                                | a glob `path`, a `mode`, and a `reason`                                |
| `[[stub]]`                                        | a recording program on the step's `PATH`                               |

What a reader would not guess:

- The fixture is built in this order: remotes, `files/`, checkouts, worktrees, the commit of the workspace root when
  `workspace_git` is true, the raw git calls, `dirty/`, then `read_only`.
- `read_only` directories (`.` or inside the workspace, never `.git`) lose write permission last, so a step fails where
  it creates or removes an entry. Permissions do not bind root.
- To remove a path in the fixture, use a git alias with `workspace_git = true`, as `setup/env-registration-gone` does.
  Nothing checks the alias's shell command, so keep its paths relative and inside the workspace.
- A step's `stdout` is `text` (the default), `json`, or `json-lines`. Only JSON is compared.
- Every path is relative and stays in the tree; no argument or `env` value starts with `/`, so name a path through
  `<ROOT>`. A step's `env` adds variables and replaces none of the pinned environment. Breaking any of this makes the
  scenario malformed and nothing runs.
- A `[[stub]]` call leaves `calls/<nnn>.json`, numbered in start order within the step, with the program, argv, cwd, and
  the declared `env` variables that were set. Its stdin is stored but never compared.
- A step's `PATH` holds no `winter`, so a nested call that gets past its refusal fails to start and can look exactly
  like the refusal. Prove which refusal was made with a crate test, as `crates/cli/tests/nested.rs` does.
- `message_text` lists JSON pointers (`*` matches any one key or index) whose string's text is not compared.
- Every comparison rule must relax something: a `message_text` pointer, fan-out, or file rule that does not read or
  matches nothing fails the comparison, and bless refuses the scenario. Remove a rule that no longer applies. A
  `git_config_ignore` key that no repository has is the exception.

### Seeding an earlier run

Bare `setup` never advances an existing checkout, so a scenario of a change between two runs starts from the earlier
run's artifacts. Take them from a `--keep` tree of a bless run over the earlier state, never by hand: put projected
skill links and skill and agent copies in `dirty/`, with every absolute path rewritten to `<ROOT>`, and seed the earlier
exclude file and `AGENTS.winter.md` as `setup/extension-opted-out` does. A seeded agent copy compares in sync only when
the binary would write the same bytes.

### File comparison

After a step, a file whose name ends in `.toml` compares as parsed TOML, ignoring formatting, comments, and table key
order but not values or array order; a file that does not parse falls back to bytes. Every other file compares by bytes.

`[[compare.file]]` overrides this. Its `path` is a glob over root-relative paths (`*` within a segment, `**` across),
and the first matching rule wins. Its `mode` is `bytes`, `toml`, `presence`, or `ignore`. Use `bytes` with a reason when
the behaviour pins exact text.

The freshly built fixture is always compared byte for byte, with no file rules, so a changed starting fixture is never
hidden.

## Add and record a scenario

1. Write `scenarios/<command>/<name>/scenario.toml` and the starting workspace in `files/`. The step `args` are the
   command line the binary is given.
2. Record it with `cargo dev bless <id>`, such as `cargo dev bless env-index/alias-suggested`.
3. Read `record/`: the stored exit code, JSON, and state are what the binary must keep doing. Read `stderr` and text
   `stdout` too; they are stored to be read, not compared.
4. Replay it with `cargo scenarios <id>`, and commit the scenario directory with its record.

Bless options:

| Option          | Effect                                                                 |
| --------------- | ---------------------------------------------------------------------- |
| `--rerecord`    | Replace an existing record.                                            |
| `--keep`        | Keep both fixture trees of each scenario and print their paths.        |
| `--all-missing` | Record every scenario with no record; takes no id and no other option. |

Bless prints `recorded <id>`, `refused <id>: <reason>`, or `skipped <id>: …` per scenario. It exits 0 when everything
asked for was recorded or skipped, 1 on a refusal, an unstable record, or a failed build, and 2 on bad arguments. It
refuses:

- the whole run when no executable git is on `PATH`;
- a scenario that is malformed, already has `record/` without `--rerecord`, or has a `record-*` entry beside it;
- an unstable record: bless runs every scenario twice in trees with different roots and writes nothing when they differ,
  because the behaviour depends on something the fixture does not fix;
- a record holding a file this repository's ignore rules match or git would not take.

### Record again

Record again with `--rerecord` when the pinned behaviour changed on purpose, or when the description, `files/`,
`dirty/`, a stdin file, or the pinned environment changed; replay fails such a scenario as stale until then.

During a rerecord the old record waits in `record-<suffix>/record`. A killed run leaves `record-<suffix>` directories,
and bless refuses the scenario until they are gone. To recover:

1. If one holds the previous record (`record-<suffix>/record`), delete any `record/` and move the previous one back to
   `record/`.
2. Otherwise the scenario had no record; delete any `record/`.
3. Delete every `record-<suffix>` directory and run bless again.

## Replay and filters

`cargo scenarios` replays every scenario; `cargo dev gate full` runs it as its last step. Arguments are filters, and a
scenario runs when its id contains one. Everything a filter leaves out is skipped and not counted, malformed scenarios
included, though the whole root is still read. `--list` prints each id with its state and replays nothing:

| State        | Meaning                                                                            |
| ------------ | ---------------------------------------------------------------------------------- |
| `recorded`   | Has `record/`; only replay shows whether it is current and whole.                  |
| `unrecorded` | No `record/`. Replay fails it.                                                     |
| `deferred`   | Needs a facility the runner lacks. Replay counts it but neither runs nor fails it. |
| `malformed`  | The description or the directory breaks the format. Replay fails it.               |

`WINTER_SCENARIO_JOBS` sets how many scenarios replay at once. Replay prints one line per scenario and a last line
counting passed, failed, and deferred.

## Read a replay failure

A failed scenario prints `FAILED <id>`, then one block per difference: the dimension, the step, and the subject, with
recorded and observed values as a unified diff. The first lines of each failing step's stdout and stderr follow.

| Dimension     | What differs                                                                       | Look at                                          |
| ------------- | ---------------------------------------------------------------------------------- | ------------------------------------------------ |
| `Exit`        | A step's exit code or signal                                                       | `steps/<nn>/exit-code` and the step's stderr     |
| `Json`        | The JSON a step printed; the subject is a pointer                                  | `steps/<nn>/stdout.json`                         |
| `Tree`        | A path added, missing, or changed                                                  | `steps/<nn>/after/tree.txt`                      |
| `Files`       | A file's content; semantic TOML differences show only here                         | `steps/<nn>/after/files/`                        |
| `Git`         | Refs, status, config, log of a repository                                          | `steps/<nn>/after/git.txt`                       |
| `Calls`       | Calls to stubbed programs: the `count`, or one call                                | `steps/<nn>/calls/`                              |
| `Fixture`     | The built fixture differs from the record's; the binary never ran                  | The fixture builder or git changed: record again |
| `StaleRecord` | `meta.toml` names another environment or description, or is lost                   | Record again                                     |
| `Malformed`   | The scenario itself; also an unrecorded one or a record that lost or gained a file | `scenario.toml` or the named entry               |

Replay compares the exit code, the parsed JSON, the tree listing, files under the [file comparison](#file-comparison)
rules, and the git state. It never compares stderr or stdout as text, so a message there never fails replay, but a
string inside compared JSON does unless a `message_text` pointer names it. The tree listing keeps only whether a file
has an execute bit. A failing `--json` run that prints nothing stores an empty `stdout.json`, as `repo-remove/not-found`
does.

## Keep the tree

With `WINTER_TEST_KEEP=1`, replay keeps the tree of each failed scenario and prints its path. A scenario that fails
before its fixture is built, malformed, unrecorded, or stale, has no tree. In a kept tree, `workspace/` is the workspace
the steps ran in and `remotes/` holds the fixture's remotes. Remove the tree when done.

## Mark a facility

A scenario whose behaviour needs more than a process run to its end in a fixture tree names the facility in `needs`:

| Facility      | The behaviour needs                                        |
| ------------- | ---------------------------------------------------------- |
| `pty`         | a terminal on a standard stream: prompts, colour, progress |
| `signal`      | a signal delivered during the step                         |
| `clock`       | controlled time: timeouts, backoff, compared timestamps    |
| `daemon`      | a process that outlives the step                           |
| `follow`      | output observed while the process still runs               |
| `provider`    | a live service provider beyond a recording stub            |
| `network`     | a transport other than the fixture remotes                 |
| `concurrency` | two invocations overlapping in time                        |

The runner supports none of them yet, so such a scenario is deferred: replay lists and counts it without running it, and
bless skips it. Mark the facility rather than leaving the scenario out; the deferred count is the record of what is not
yet verified.
