# Where a change goes

Most changes add a file that something discovers, and edit no file another change also edits. This document lists what
is discovered, what is a shared edit, and the files each kind of change touches. The packages and their boundaries are
in [structure.md](./structure.md).

## What is added without editing a tracked file

| Adds                    | Where                                                       | Discovered by                        |
| ----------------------- | ----------------------------------------------------------- | ------------------------------------ |
| A command               | `crates/core/src/commands/`, as [below](#a-command)         | The library's build script           |
| A component test file   | `crates/core/tests/<subject>.rs`                            | Cargo's test-target discovery        |
| An executable test file | `crates/cli/tests/<subject>.rs`                             | Cargo's test-target discovery        |
| A context document      | `context/<area>/<subject>.md`, linked from the area's index | Nothing: the index is edited by hand |

A visible command also has a topic, and the reference to that topic is a [shared edit](#what-stays-a-shared-edit); see
[A command](#a-command).

## What stays a shared edit

| Change                                    | File                                                                                                                                                                                                 |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A domain module                           | One `mod` line in `crates/core/src/lib.rs`, or in the parent module's file                                                                                                                           |
| A service interface item | Its module under `crates/core/src/services/`, and a named re-export on that module's `pub use` line in `lib.rs`; provider module boundaries are in [structure.md](./structure.md#modules). |
| A provider host method | `crates/core/src/services/host.rs` and every implementation; OS ownership is in [structure.md](./structure.md#modules). |
| A `Contribution` kind                     | `crates/core/src/extensions.rs`: the variant, and its arm in `extensions::adopts`                                                                                                                    |
| A `Termination` variant                   | `crates/core/src/termination.rs`                                                                                                                                                                     |
| A `CommandError` or `ConfigError` variant | `crates/core/src/termination.rs`                                                                                                                                                                     |
| A port, or a field of `Context`           | `crates/core/src/context.rs` and `crates/core/src/process.rs`                                                                                                                                        |
| A third-party crate                       | The package's `Cargo.toml`, and `Cargo.lock`                                                                                                                                                         |
| A module only a domain entry may call     | The list of names in `crates/dev/src/architecture.rs`                                                                                                                                                |
| A topic                                   | A Markdown file under `crates/core/topics/`, found by the library's build script, and a reference to it from `root` or from its group's topic, since the build refuses a topic `root` does not reach |

Work that is built as parallel changes lands these edits first, in one change, with the module files it declares present
and empty. The parallel changes then fill files that each of them alone owns.

## A command

A command is one file, and its place in the command tree follows from where the file is:

| File                                         | Command          |
| -------------------------------------------- | ---------------- |
| `crates/core/src/commands/<name>.rs`         | `<name>`         |
| `crates/core/src/commands/<group>/<name>.rs` | `<group> <name>` |

The build script `crates/core/build.rs` walks the directory on every build and generates the module declarations and the
registry that `crates/core/src/parse.rs` builds the parser from. Nothing else registers commands. The directory exists
only while it holds a command file, since git tracks no empty directory, and without it the registry is empty and the
build passes.

Root help groups commands by purpose. `-h` is the short form of `--help`, and `help` resolves a group or command path
through the same generated tree. For the runnable parent, `provision clean` chooses the child; `provision -- clean`
passes `clean` as a positional to the parent.

The build fails when an entry under `commands/` breaks one of these rules, and the first line the build script writes to
its error output starts with the offending path:

- The file stem matches `[a-z][a-z0-9_]*`. The command's name is the stem with each `_` replaced by `-`.
- A directory is one of `env`, `inspect`, `repo`, `service`, `standalone`, or `provision`. A group without a runnable
  parent exists only while it has a discovered child. `provision` is the sole group that may also have a runnable
  root command (`provision.rs`); its children live under `provision/`. Group descriptions and parent rules live in
  `crates/core/src/groups.rs`.
- A file sits in `commands/` or in one group directory, and nothing sits deeper.
- Every file is a `.rs` file, and none is `mod.rs`.
- The file's text contains the identifier `REGISTRATION`.

The file defines `pub(crate) const REGISTRATION` of the type `crate::registry::Registration`, in one of two forms:

- `Registration::Command { args, run, hidden }`. `args` receives the node, already named from the file, and returns it
  with its description, arguments, and options. `run` is called once parsing has succeeded, with the parsed arguments
  and the `Context`; it writes the result through the context and returns a `Termination`. A hidden command is left out
  of help and still dispatched.
- `Registration::Alias { of }`, a second name for a sibling command in the same group, with the same arguments and the
  same `run`. `of` is the sibling's command name.

A unit test in `crates/core/src/parse.rs` checks the registry as a whole and fails naming the file that registers the
offending entry: an alias of something that is not a command beside it, an alias of an alias, or a top-level command
with the name of a group that disallows a runnable parent.

An option that takes a value is declared with `allow_hyphen_values(true)`, so that the token after it is its value
whatever it looks like: `--source-override -x`. A positional is never given that setting, and a positional that
starts with `-` needs `--` before it. The unit test
`every_value_taking_option_accepts_a_value_that_starts_with_a_hyphen` in `crates/core/src/parse.rs` checks every option
of the root and of every registered command, and fails naming the command and the option.

An option takes one value each time it is given: the parser's reading of the command path steps over one token after an
option that takes a value. The unit test `no_option_takes_more_than_one_value_at_one_giving` in the same file fails
naming the command and the option that takes more tokens than one, whether it is declared with a number of values or
with more than one value name; it reads the count from the built tree.

A command file defines one parser node and reads its typed parameters. Keep shared code outside `commands/`.
Domain modules own decisions about workspace state. A shared CLI adapter may take `Context` and typed parameters
from sibling commands to build ports, call the domain, render events, and map outcomes to `Termination`:

- `bootstrap_command::run` selects reconciliation for `setup`, `setup --all`, or `env create`.
- `provision_command::run` executes the request built by `provision` or `provision clean`.
- `standalone_command::run` handles repository selection and reporting for `standalone update` and `standalone freeze`.

The command file and its adapter, when shared, divide these responsibilities:

- the node's arguments, and the typed parameters read from the parsed arguments. Its `params` returns `Result<Params,
  Termination>` and reads a value the node's parser requires or defaults through `arguments::required`. When the parsed
  arguments do not hold that value the fault is the node's own parser, so `required` answers an internal failure, which
  `run` returns; a command file builds no usage error for it;
- one call into a domain module, which is handed `cx.files`, `cx.file_writer`, and `cx.cwd` as they are, and
  `cx.programs` as well when it starts a program, and `cx.tracer` when it opens an operation span. For services it
  builds `DispatchPorts` from the context, including `cx.host`; it constructs no OS adapter and calls no host method
  itself. `DispatchPorts` borrows the loaded workspace and the providers, so such a file also loads the workspace with
  the crate-root `load_workspace`, mapping its `ConfigError` to `Termination::Config`, and takes the providers from
  `services::builtin`. A domain entry that loads the workspace itself, as `env_destroy::run` and `provision::run` do, is
  instead handed `cx.host` and `cx.interrupts`, and builds `DispatchPorts` from them with `services::builtin`; its
  command file names nothing of `services`. For a domain entry that reports on stderr, the file builds a `Diagnostics`
  from `cx.err` and `cx.log` and hands it to that call. The entry writes its notices and records through it, and the command file writes
  none, except through the event sink described below;
- the mapping of that call's typed outcome to a `Termination`. The interactive `dashboard` session takes over the
  terminal, so its command file hands the whole `Context` to `dashboard::run`, which answers the `Termination` itself;
- the text of the human line and the fields of the `--json` document, written as [below](#writing-the-result).

A domain entry that reports each step of a run as it is reached takes an event sink, a closure the CLI adapter builds
over `output::Results`. The sink is called once per event, with the `Diagnostics` of the entry where it has a row for
stderr to write. It writes a `--json`
event through `Results::event` and a human row of stdout through `Results::line`. A human row that belongs on stderr is
the one exception to "the command file writes none": the sink writes it through `diagnostics::notice`, because it is a
row of the command's own result and not a notice of the domain. `standalone_command` uses it for the row of a pin error and the
row of a run that had errors. For `setup` and `env create`, `bootstrap_command` calls `bootstrap::text`, which returns a `TextStream` and
row, or no row for a successful command completion. Failed targets, repository errors, non-zero command
completions, and the warnings of a detached or parked worktree are stderr rows; the sink writes them through
`diagnostics::notice`, and stdout rows through `Results::line`. JSON events still go through `Results::event`, including successful command completions. Every other
line on stderr of such a run is still written by the entry.
An `Err` from the sink is the ending of the invocation, which the entry hands back for the command file to return.

A command that takes no sink, and whose text result has rows that belong on stderr, has its domain module write them
once the result is written, so that the command file still writes none: `connect` and `disconnect` call
`tracking::report_stop`, which writes the failed and not attempted rows of a stopped text run, writes nothing under
`--json`, and answers whether the run stopped.
`inspect agents` calls the crate-private `agent_models::matrix::report_unmatched` only after a successful human stdout
write; the helper writes the unmatched-override notice through `diagnostics::notice`. JSON never calls it.

A command that asks before it changes something calls `confirm::confirm` with `cx.out`, `cx.stdin`, and the question,
before any mutation, returns its `Err` as the ending, and writes the prompt nowhere else. It takes one of two shapes,
by which side decides whether to ask.

Where the command file decides, and shows what the answer is about, it calls one domain entry before the question, which
only reads, and one after it, which changes: `prune` calls `prune::survey` and then `prune::prune`. Its sink writes a
refresh of the exclude blocks as `setup` does, through `bootstrap::text`, or through `bootstrap::document` under
`--json`.

Where the domain entry decides, because its contract has one call select, ask by rules of its own, and change, the
command file hands it a closure that asks and makes that one call. The entry calls the closure after the selection and
before it changes anything, and hands back its `Err` as the ending: `env destroy` calls `env_destroy::run`,
`reset` calls `history::reset::run`, and `env clean` calls `history::clean::run`. The closure
writes what is about to happen through `output::Results` and asks through `confirm::confirm`. It and the event sink both
write stdout, so the command file holds the handle once and each borrows it only while it writes.

A command file does not spell its own command path as a string literal. The path follows from where the file is.
Read `arguments::invocation(&command)` in `args` for custom usage and examples. The path reaches `run` as
`cx.invoked`, with the usage of the node.

A command defers the interrupt, with `cx.interrupts.defer()`, only around work it must see to an end: a child process it
must outlive or, in a domain entry, the provider calls of a dispatch or collection, or a wait that ends on a noted
interrupt. It calls `release` once that work has ended. While it defers, an interrupt ends nothing and is only noted.
The command reads `cx.interrupts.pending()` after its `release`, and when it is true ends the invocation: a pending
interrupt always ends the invocation, and nothing clears `pending` within one. A command whose loop outlives every
child may also read `pending()` while it defers, to end the loop, and reads it again after its release. Every other command leaves the interrupt alone, and the handler of the binary ends the
process at once. A process that started with SIGINT ignored has no handler, and there `pending` stays false. A
program-port call given `interrupts` defers and releases around its child on the command's behalf, which is how a
command defers around a lookup's child; the command still reads `pending()` after the call, and ends the invocation when
it is true. `service_status` of `services/commands.rs`, which a command file calls as `crate::service_status`, likewise
defers on its command's behalf, around the collection of status, and reads `pending()` itself: its command file converts
the answer and touches no `Interrupts`. `service_down` does the same around its dispatch, `service_up` defers around
each dispatch and around the wait, and `restart` of `services/restart.rs`, called as `crate::service_restart`, and
`logs` of `services/logs.rs`, called as `crate::service_logs`, defer around their provider calls; their command files
map the answer and touch no `Interrupts`. `env_destroy` defers nothing around its service stop, and reads `pending()`
after the dispatch, since a provider's call may have deferred around its own child. `provision::run`, which `provision`
and `provision clean` call, defers around the whole run and not only around one child: from the first phase until the last closing
event is written, and not under `--dry-run`. While it defers, the run reads `pending()` after each command, lookup, and
service-check call, as well as after it has released, so an interrupted run starts nothing more and still closes every
phase. A pending interrupt ends the invocation all the same, also where the run completed.

A command file names none of these:

| Area                                 | Names a command file may not hold                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| The file port                        | `ReadFiles`, `WriteFiles`, `ScratchFiles`, `OsFiles`, `LogFiles`                                                                                                                                                                                                                                                                                                                                                                                                   |
| The program port                     | `RunPrograms`, `OsPrograms`                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| The provider interface and host | `ServiceProvider`, `ProviderHost`, `services::provider`, `services::host` |
| Hook and script seams | `hooks::`, `scripts::` |
| Modules a domain entry stands on     | `workspace_root`, `workspace_files`, `config_file`, `config_load`, `config_lock`, `config_merge`, `config_model`, `config_edit`, `state_registry`, `environments`, `drift`, `workspace_exclude`, `git::`, `checkout::`, `env_selection`, `worktree::`, `nested::`, `fan_out`, `integration`, `load_select`, `scope_env::resolve`, `scope_env::lookup`, `provision::plan`, `provision::execute`, `provision::services`, `provision::preview`, `provision::teardown` |
| File formats                         | `toml::`, `toml_edit`                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| Writing, and how a failed write ends | `writeln!`, `write!(`, `to_writer`, `InternalError`, `Backtrace`                                                                                                                                                                                                                                                                                                                                                                                                   |

The architecture test checks the names by scanning each file under `crates/core/src/commands/` as text. A test module
and a comment are checked like the rest, and a failure names the file, the line, and the name.

The list is a deny-list, and the scan sees nothing but these names. It cannot tell one call from logic of its own that
is written without them, and it does not see a module that is not on the list. A file that holds none of the names can
still reach what they stand for:

- an item of a listed module through a re-export, by name or through a glob import of the crate root: the test module of
  `commands/repo/remove.rs` names `crate::RepositoryKind`, which `config_edit.rs` defines;
- a crate under another name: after `use toml as t;` no line holds `toml::`;
- a port through the handles of the context: `cx.files.read(..)`, `cx.file_writer.update(..)`, and `cx.programs.run(..)`
  name no type of a port, and `cx.out.write_all(..)` writes with none of the listed names.

Those remain a matter of review. A change that adds a module only a domain entry may call adds its name to the list in
`crates/dev/src/architecture.rs`.

Its tests are unit tests of the argument mapping in the file itself, and a component test at
`crates/core/tests/<group>_<name>.rs` for its behaviour in process, run through the scaffold
`crates/core/tests/support/in_process.rs`. [testing.md](../standards/testing.md) describes the tiers.

Command files are declared only in generated code, which `cargo fmt` does not follow. The driver's format step names
each of them explicitly, so they are checked and rewritten like every other source;
[development.md](../tooling/development.md#formatting) describes the step.

The verifiability matrix has a manual method for a change to discovery itself:
[`workspace:manual-registration`](../verification/matrix.md#workspacemanual-registration).

A change that adds a command adds its topic under `crates/core/topics/`, with the command path joined by `/` as its id,
as `env/index`, and a reference to it from its group's topic, or from `root` for a command outside a group; that
reference is a [shared edit](#what-stays-a-shared-edit). A change that adds a group, by adding its first command, adds
the group's topic too, with the group's name as its id, and a reference to it from `root`. A hidden command and an alias
need no topic. Unit tests in `crates/core/src/topics.rs` fail for a command or a group without its topic, and for a
command span in a topic other than `safety` that the parser does not accept as a command to run.

### Writing the result

`run` ends by writing its result through `crates/core/src/output.rs`, and returns what that call returns:
`output::document` with the document under `--json`, and otherwise `output::line` with the human line, or `output::text`
with a human result of several lines, each ended by its newline, and of no line at all; `output::bytes` takes the
place of `output::text` for a result that need not be UTF-8, as the diffs of `diff`. The command file builds the
value and the text, and never writes to a handle itself or inspects a write error. Where the written result carries a
failure, `run` returns `Termination::Reported` in place of the success of the write, as `connect` and
`disconnect` do for a stopped run. The parser writes nothing:
`crates/core/src/process.rs` writes the help and the version line the parser answers through the same module, with
`output::text` and `output::line`.

Each of the four functions hands its result to the handle whole, in one write. A line-buffered handle then keeps
nothing of a write that fails, so the diagnostic of that failure is still written after it.

A result of several pieces, rows written as they happen or a stream of `--json` events, goes through `output::Results`,
which `run` builds over the stdout handle. `Results::line` writes one human line and `Results::event` one line of JSON,
each in one write, and `event` then flushes the handle, so a reader sees an event when it happens. Each answers
`Result<(), Termination>`. The first `Err` is the ending of the invocation: the command returns it and writes nothing
more to stdout.

`Termination::from_write_error` in `crates/core/src/termination.rs` is the one classifier of a failed write or flush of
stdout. `output.rs` calls it for a write of a result and for the flush after an event, and the binary calls it for its
final flush, where it replaces the ending only when that ending's exit code is 0. Two writes to stdout lie outside
`output.rs`, and each has its error classified by it: `confirm::confirm` writes and flushes its question, and the
capture writer of `log_writer.rs` echoes each line it captures, with its flush, and calls it in the
`From<WriterError>` of that module. No other code inspects such an error:

| The write                                   | Ending                                                                              |
| ------------------------------------------- | ----------------------------------------------------------------------------------- |
| Succeeds                                    | `Termination::Success`                                                              |
| Fails with `std::io::ErrorKind::BrokenPipe` | `Termination::BrokenPipe`: exit 1 and no diagnostic, since the reader closed stdout |
| Fails with any other error                  | `Termination::Internal(InternalError::Unexpected { .. })`, with the error as source |

A domain entry of a `service` command answers a `ServiceEnd`, which the command file converts into its `Termination`
and nothing more; `restart` of `services/restart.rs` and `logs` of `services/logs.rs` alone answer their own
`Restarted` and `LogsEnd`, which their command files map. The
one `From<ServiceEnd>` beside the entries maps `Refused` to `Termination::Reported`, `Failed` to `Termination::Provider`,
`Aborted` to `Termination::Aborted { interrupted: true }`, and `Interrupted`, `BrokenPipe`, and `Success` to the ending
of the same name. An entry with a result writes it itself: `service_status` and
`service_catalog` of `services/commands.rs` are handed the stdout handle and write their document through `output`.
`ServiceEnd` has no internal failure, so here a write that fails with an error other than a broken pipe is the one
exception to the table: the entry writes the internal failure's error line and answers `Refused`. `logs` writes its lines
through `output` too, and `LogsEnd` holds no internal failure either: after any failed write it answers `closed`, so the
exit is 1, and writes the internal failure's error line when the error is not a broken pipe.

A document that cannot be encoded was never handed to the handle. `output::document` ends it as the same internal
failure, built through `InternalError::unexpected` with the encoder's error as source.

## A domain module

A domain module is a file `crates/core/src/<domain>.rs`, with its children in `crates/core/src/<domain>/`, declared by
one `mod` line in `lib.rs` or in its parent. Modules stay private; what the binary or a test needs is re-exported by
name from `lib.rs`.

A step that runs a declared hook, probe, or lint script uses the preflight and call of `crates/core/src/scripts.rs`;
[structure.md](./structure.md#modules) owns that boundary. Its tests use scripts written into the isolated tree.

The domain entry normally returns a typed value or the module's failure. `dashboard::run` takes the whole `Context`
and answers the ending itself; `env_reset::run` returns a report or an early `Termination` for configuration or
selection failure. For other typed failures the command file maps the failure:
`repository_catalog::remove` fails with `RemoveError`, a sum of the
module's own that the command file takes apart into `Termination::Command` and `Termination::Config`,
`repository_catalog::add` fails with `AddError`, whose three variants become `Termination::Command`,
`Termination::Config`, and `Termination::Internal`, `index_lookup::answer` fails with `ConfigError` alone, which becomes
`Termination::Config`, and `repository_catalog::list` and `locations::list` each fail with a `ListError` of their own,
whose variants `Config` and `Internal` become `Termination::Config` and `Termination::Internal`: the command file boxes
what each of the two carries, and so never names the type of an internal failure. The `ListError` of `locations::list`
has a third variant, `Repo`, for a git call of a worktree probe that failed, which becomes `Termination::Repo`. It holds
its error in a box already, because a `Result` whose error is as wide as a `RepoError` is refused by the `clippy` step,
and the command file hands that box on. `pins::repin::repin` and `pins::freeze::freeze` fail with `PinError`, whose
three variants hold their errors in boxes that become `Termination::Repo`, `Termination::Config`, and
`Termination::Internal` as they are, and it answers a `RunEnd` otherwise: a completed run becomes `Termination::Success`
or, when an outcome was a pin error, `Termination::Reported`, and a run the sink stopped becomes the ending the sink
gave.

`bootstrap::reconcile` returns `InitError` for an initial configuration or internal failure, with boxed errors mapped
to `Termination::Config` or `Termination::Internal`. Otherwise it returns `RunEnd`: a successful completion maps to
`Termination::Success`, a completion with reported failures to `Termination::Reported`, and a stopped run to the
original sink ending. Its orchestration and worker boundaries are owned by [structure.md](./structure.md#modules).

`bootstrap_command` calls `env_create::init_env` for `env create` and `env_create::init_all` for `setup --all`. Both
fail with `EnvInitError`: `Config`, `Repo`, and `Internal` become `Termination::Config`,
`Termination::Repo`, and `Termination::Internal`, their errors boxed already, and `EnvName` and `Refused`, a
`BootstrapError` for the target `workspace`, become `Termination::Command`. Otherwise they answer a `RunEnd`, mapped as
that of `bootstrap::reconcile`.

`env show` renders `Shown` as text or one JSON document. It maps `ShowError::Config` and `ShowError::Env` to
`Termination::Config` and `Termination::Env`, and `ShowError::Interrupted` to `Termination::Aborted` with
`interrupted: true`. See [the module map](./structure.md#modules) for the inspection boundary.
`env reset` uses the separate `env_reset` domain for environment-wide
preflight, reset, and disconnection. The root `reset` remains the explicit-ref operation in `history::reset`.

`tracking::connect` and `tracking::disconnect` fail with `TrackingError`: `Config` becomes `Termination::Config`,
`EnvName` and `Selection` become `Termination::Command`, and `Internal` becomes `Termination::Internal`. Otherwise they
answer a `TrackingRun`: once its result is written, a stopped run becomes `Termination::Reported`.

`env_destroy::run` fails with `DestroyError`, only before its question: `Config` and `Internal` become
`Termination::Config` and `Termination::Internal`, and `EnvName` and `Selection` become `Termination::Command`.
Otherwise it answers `Destroyed`: the command file writes the line `NoMatch` carries, and maps the `RunEnd` of `Ran` as
for `bootstrap::reconcile`.

`refresh::fetch` fails with `RefreshError`: `Config` becomes `Termination::Config`, `EnvName` and `Selection` become
`Termination::Command`, and `Internal` becomes `Termination::Internal`. Otherwise it answers a `RunEnd`: a completed run
becomes `Termination::Success` or, when a repository failed, `Termination::Reported`, and a stopped run the ending it
holds. A run that completes without having sent `Started` had nothing to fetch. `refresh::write_event` writes one of its
events, as its `--json` lines or its human row, and is the body of the sink of both `fetch` and `status --fetch`:
the row of a command's own result on stderr is written there, through `diagnostics::notice`, so that the two command
files cannot differ.

`refresh::pull` fails and answers the same way as `refresh::fetch`: a completed run that did not succeed becomes
`Termination::Reported`.

`merge::merge` fails with `MergeError`, only before any repository is merged except for `Internal`: `Config` becomes
`Termination::Config`, `EnvName`, `Selection`, and `RefToken` become `Termination::Command`, and `Internal` becomes
`Termination::Internal`. Otherwise it answers a `RunEnd`, mapped as that of `refresh::fetch`. A run that completes
without having sent `Started` had nothing to merge.

`history::reset::run` fails with `ResetError`, only before any effect: `Config` becomes `Termination::Config`,
`EnvName`, `Selection`, and `RefToken` become `Termination::Command`, `Repo` becomes `Termination::Repo`, and
`Internal` becomes `Termination::Internal`. Otherwise it answers a `RunEnd`, mapped as that of `bootstrap::reconcile`:
a refused run, and one git failed part way, complete without success. Its closure asks as that of `env destroy` does,
and its sink buffers the rows of the text table until the run completes.

`history::clean::run` fails with `CleanError`, only before anything is removed: `Config` becomes `Termination::Config`,
`EnvName` and `Selection` become `Termination::Command`, `Repo` becomes `Termination::Repo`, and `Internal` becomes
`Termination::Internal`. Otherwise it answers a `RunEnd`, mapped as that of `bootstrap::reconcile`: a run git failed
part way completes without success. Its closure asks as that of `env destroy` does. Its sink takes no `Diagnostics` and
buffers nothing: each worktree's paths are written as their event arrives, and every text row, those of a stopped run
included, goes to stdout.

`provision::run` fails with `ProvisionError`, only before the first phase, which the one `From<ProvisionError>` beside
it maps: `Config` and `Internal` to `Termination::Config` and `Termination::Internal`, `Command` to
`Termination::Command` as `CommandError::Provision`, and `EnvName` and `Selection` to `Termination::Command`. Otherwise
it answers `Provisioned`: `provision_command` writes the line `NoMatch` carries, returns the ending of a stopped `Ran`, and
maps `Interrupted` to `Termination::Aborted { interrupted: true }`. For a completed run it writes the line
`provision::closing_line` answers, that of a text preview, and returns what `provision::completed` makes of that write
and the run's success. The body of the sink of both `provision` and `provision clean` is `provision::write_event`, as
`refresh::write_event` is for a fetch, so that the two command files cannot differ.

`status::run` fails with `StatusError`, whose variants `Config` and `Collection` become `Termination::Config` and
`Termination::StatusCollection`, each box as it is; a refusal of the fetch it runs first is among the collection errors.
Otherwise it answers a `StatusEnd`: `Collected` carries the document, the text, and the exit code, so the command file
writes one of the two and, where that write succeeds and the code is not 0, returns `Termination::Reported`, and
`Stopped` is the ending the sink gave.

`diff::diff` fails with `DiffError`: `Config` becomes `Termination::Config`, `EnvName` and `Selection` become
`Termination::Command`, `Repo` becomes `Termination::Repo`, and `Internal` becomes `Termination::Internal`. Otherwise it
answers `Diffs`, which is written whole.

`push::push` fails with `PushError`: `Config` becomes `Termination::Config`, `EnvName` and `Selection` become
`Termination::Command`, and `Internal` becomes `Termination::Internal`. Otherwise it answers a `PushReport`, which is
written whole; once written, a report that is not a success becomes `Termination::Reported`.

`history::checkout` fails with `CheckoutError`, only before any worktree has moved: `Config` becomes
`Termination::Config`, `EnvName`, `Selection`, `RefToken`, and `History` become `Termination::Command`,
`Repo` becomes `Termination::Repo`, and `Internal` becomes `Termination::Internal`. Otherwise it answers a
`CheckoutReport`, which is written whole; a refusal, and a failure after a worktree moved, are rows of it, and once
written, a report that is not a success becomes `Termination::Reported`.

`restack::run` plans the chain and, unless refused or previewed, executes it. It fails with `RestackError` before
execution: `Config`, `Repo`, and `Internal` become their matching `Termination` variants, each box handed on as it is,
and `RefToken` becomes `Termination::Command`. Chain validation maps `ChainError` to `Termination::Command`. Otherwise
it answers `Restacked`: `Refused` carries refusals, `Planned` the dry-run links, and `Ran` the links and execution
report. The command file renders each as one document or text result; only after a successful write does a refusal or a
stopped execution become `Termination::Reported`. A failed result write keeps its own ending.

`prune::survey` fails with `SurveyError`: `Config` becomes `Termination::Config`, and `Refused`, a `BootstrapError`,
becomes `Termination::Command`. `prune::prune` answers a `PruneEnd`: a completed run becomes `Termination::Success`
whatever each removal reported, and a stopped run the ending the sink gave.

`prune::orphan_document` is the JSON row of an orphan that `prune` and `status` share.

An entry that reports a condition on stderr takes a `&mut Diagnostics`, the borrow of the stderr handle and the log its
command file built, and writes through `crates/core/src/diagnostics.rs`: `repository_catalog::list` writes the drift
notice that way before it returns its list, and `locations::list` a record for each git call that failed. `Diagnostics`
is no port: neither `Context` nor the process `Invocation` carries it. The provider's `ProviderInvocation` borrows it
for a provider call; [structure.md](./structure.md#modules) owns its worker buffering.

Changes to provider boundaries also follow
[`workspace:manual-provider-context`](../verification/matrix.md#workspacemanual-provider-context), which checks the
boundary claims the token scanner cannot establish.

For `env export`, `scope_env::print`, re-exported as `print_env`, loads the whole workspace configuration, reads its registry, then
calls `compute` with `Consumer::Print`. It returns `ScopeEnv`, and neither allocates an index nor writes a file.
Configuration and registry failures precede scope validation, even for `workspace`. Its `EnvCommandError::Config`
and `EnvCommandError::Env` carry the boxed configuration and computation errors respectively, for the caller to hand
on unchanged.

## An error

`Termination` has one variant per way an invocation ends, and each error enum it carries has one variant per failure. A
variant is added by the behaviour that first returns it, or ahead of it by the first change of [work built as parallel
changes](#what-stays-a-shared-edit), in `crates/core/src/termination.rs`. A new variant that carries an error type holds
it in a `Box`, under the rule on the width of `Termination` in [rust.md](../standards/rust.md#errors). A new variant
also adds its name, as a literal, to `Termination::error_type`, whose match over the variants has no catch-all arm. That
function answers the name of every ending whose exit code is not 0, for the `error.type` attribute of a trace span. The
names are a closed vocabulary: a name is never renamed, and never given to another ending. A domain module's own error
enum lives in the module; `CommandError` gains a variant that wraps it, and `lib.rs` re-exports the enum with the types
its variants carry. [rust.md](../standards/rust.md#errors) has the rules an error type follows.

## An extension consumer

An extension consumer is a step that takes something from the repositories the workspace declares as extensions: a
projection, a context row, an exclude line, a hook, a probe, a dependency. It reads which repositories those are, and
what each declares, only as follows. [structure.md](./structure.md#modules) describes the modules named here.

Membership comes from the `ExtensionSet` that `extensions::resolve` answers for the loaded workspace. A command resolves
once and hands that one set to every step that needs it, so that all of its steps act on one snapshot of the
configuration. Two flows resolve more than once:

- `setup` resolves twice for its own steps in `bootstrap::reconcile`, where [structure.md](./structure.md#modules)
  places the two resolutions, and once more to dispatch `on_workspace_reconcile`. `reconcile` keeps the second set
  bound, and every later extension step of `setup` other than hook dispatch takes that set and resolves nothing
  itself.
- Hook dispatch resolves at each dispatch, so a command that dispatches for several targets resolves once per dispatch.

A step never builds the membership itself from the repository entries of the configuration. After a checkout a step
made itself, it calls `extensions::refresh_manifest` on that member to see a manifest the checkout brought, and does
not resolve again.

Whether a step takes a contribution from one extension is the answer of `extensions::adopts` for the workspace's
`adopt_extensions` mode, that `Extension`, and the `Contribution` the step consumes. A step decides this for one
extension from nothing else: not from `RepositoryCommon::extension`, not from the `adopt_extensions` mode read by
itself, and not from whether `winter-ext.toml` is present, which `Extension::manifest` already holds and `adopts`
already weighs. A new contribution kind is a [shared edit](#what-stays-a-shared-edit), not a test in the step.

One step departs from this as its specification gives: `agent_models::overrides::check_overrides` asks `adopts` under
the `all` mode when the workspace's mode is `none`, because it reads agents under `none` as the reference does, though
nothing is projected there.

For extension contributions, `extensions::load_manifest` is the shared reader for `winter-ext.toml`; pass the
member's `manifest` flag as `present`. Legacy service declarations are never executed as providers. The lifecycle-hook
policy for legacy service registrations is owned by
`winter-workspace context env/destroy`.
The lint exemption pass separately reads the manifest of the checkout being checked, without extension membership or
adoption.
The load caches nothing, and a step calls it on each use and keeps no manifest from one use to the next. A step that
acts on what a manifest declares, by writing a file or starting a program, does so in its own code after `load`
returns, and adds nothing to `load` that writes or starts anything.

A failed load is a `ManifestError`. A step that reports it as a repository error does so as a `RepoError` whose
`message` is `RepoMessage::Manifest` holding that error, except hook dispatch, which carries it inside the hook's own
`RepoMessage` variant. Code that tells manifest failures apart matches the variant, never the rendered text.
`ManifestError::ExcludesDeclaration`, a malformed `[excludes]` table, is its own kind, and a step that treats it
differently matches `RepoMessage::Manifest(ManifestError::ExcludesDeclaration(_))`. What a step does with a failed load,
whether it reports it in another shape, fails the run, skips the extension, or carries on without what the manifest
declares, is that step's own contract, and the load decides none of it.

A warning about one extension that a step reports as an event is an `InitEvent::RepoAction` whose `action` is
`Action::ExtensionWarning`, with the extension's name as `repo`, its source as `location`, and the warning as `detail`;
`bootstrap::text` writes it on stderr. A step whose contract writes a WARNING log record instead writes it through the
`Diagnostics` it is handed, never as a line of its own on stdout or stderr. A step that runs on a fan-out worker is
handed no `Diagnostics`: a warning of its own kind is an event with an action of its own, such as
`Action::AgentParseWarning` or `Action::AgentRenderWarning` of the agent pass, and `harness::init_steps::deliver`, which
the calling thread runs on each event of `reconcile_loaded`, writes the record the action carries before the sink
receives the event. A new kind of such an action is added to `deliver`.

## A dependency

A third-party crate goes into the manifest of the package whose source uses it, and into `Cargo.lock`. The gates resolve
nothing over the network, so a changed `Cargo.lock` needs the bootstrap of
[development.md](../tooling/development.md#bootstrap) again.

A dependency between two workspace packages has to be an edge [structure.md](./structure.md#allowed-edges) allows, and a
fifth package fails the architecture test. Either one is a change to the rules in `crates/dev/src/architecture.rs` and
to that document, not only to a manifest.
