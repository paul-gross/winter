# Add a command

A command is one file under `crates/core/src/commands/`, and where the file sits is the command's path:
`commands/<name>.rs` is `<name>`, and `commands/<group>/<name>.rs` is `<group> <name>`. The build script
`crates/core/build.rs` discovers the files and generates the registry the parser is built from, so no registry is
edited. A file that breaks a discovery rule fails the build with a message that names the file and the rule.

`inspect fingerprint` (`commands/inspect/fingerprint.rs`) is the plainest command to copy; `fetch` is the one to copy
for a command that reports each step as it happens.

## The file

The file defines `pub(crate) const REGISTRATION` of type `crate::registry::Registration`: either a
`Registration::Command` with its `args`, `run`, and `hidden`, or a `Registration::Alias` whose `of` names a sibling in
the same group. A hidden command is left out of help but still runs.

A command file holds only its own node: the arguments, the typed parameters read from them, one call into a domain
module, the mapping of that call's outcome to a `Termination`, and the writing of the result. Code that several commands
share lives outside `commands/`, as the adapters `bootstrap_command`, `provision_command`, and `standalone_command` do.
Decisions about workspace state belong to the domain module.

- **Parameters.** A value the node's parser requires or defaults is read through `arguments::required`. If it is
  missing, the parser itself is at fault, so `required` answers an internal failure; the file builds no usage error for
  it.
- **Options.** An option that takes a value is declared with `allow_hyphen_values(true)` and takes exactly one value
  each time it is given. A positional never gets that setting. Unit tests in `parse.rs` check every registered command
  for both.
- **The domain call.** Hand it the context's ports as they are: `cx.files`, `cx.file_writer`, and `cx.cwd`, plus
  `cx.programs` when it starts a program and `cx.tracer` when it opens a span. A service command loads the workspace
  with `load_workspace` and builds `DispatchPorts` from the context and `services::builtin`; it constructs no OS adapter
  and calls no host method. A domain entry that loads the workspace itself is handed `cx.host` and `cx.interrupts` and
  builds its own `DispatchPorts`.
- **Stderr.** An entry that reports conditions on stderr takes a `Diagnostics` the file builds from `cx.err` and
  `cx.log`, and writes every notice and record itself. The command file writes nothing on stderr. A command whose own
  result has stderr rows but no event sink has its domain module write those rows after the result, as
  `tracking::report_stop` does for `connect`.
- **The command path.** Never spell it as a string literal. Read `arguments::invocation(&command)` in `args` for custom
  usage and examples; `run` receives it as `cx.invoked`.

`dashboard` is the one exception to this shape: it takes over the terminal, so its file hands the whole `Context` to
`dashboard::run`.

What a command file may not name is a deny-list, `COMMAND_FILE_NAMES` in `crates/dev/src/architecture.rs`, which the
architecture test checks against every line of every command file, comments and test modules included. It covers the
file and program ports, the provider interface and host, hook and script seams, the modules only a domain entry may
call, file formats, and direct writing. The scan is textual, so a re-export, a renamed import, or a call through a
context handle (`cx.files.read(..)`) gets past it; review still holds the file to the rule. When you add a module only
domain entries may call, add its name to the list.

## Writing the result

`run` ends by writing its result through `crates/core/src/output.rs` and returning what that call returns:
`output::document` under `--json`, otherwise `output::line` for one line, `output::text` for several (or none), and
`output::bytes` for output that need not be UTF-8. The file builds the value and never writes to a handle or inspects a
write error itself. When the written result already carries a failure, return `Termination::Reported` once the write has
succeeded.

A result written as it happens, rows or a stream of `--json` events, goes through `output::Results`, built over the
stdout handle: `Results::line` for a human row and `Results::event` for a JSON line, which it flushes. The first `Err`
either returns is the ending of the invocation, and nothing more goes to stdout.

`Termination::from_write_error` is the one classifier of a failed stdout write: a broken pipe ends quietly with exit 1,
anything else is an internal failure. `output.rs`, `confirm`, and the log capture writer call it; no other code inspects
a write error.

## Reporting steps through an event sink

A domain entry that reports each step as it is reached takes an event sink, a closure the command builds over
`output::Results`. The sink writes JSON events through `Results::event` and human rows through `Results::line`. A human
row of the command's own result that belongs on stderr is written by the sink through `diagnostics::notice`, the one
place the command side writes stderr. An `Err` from the sink is the ending, which the entry hands back for the file to
return.

When two commands share a sink, its body lives in the domain module so the two cannot differ: `refresh::write_event`
serves both `fetch` and `status --fetch`.

## Asking before a change

A command that asks before it changes anything calls `confirm::confirm` with `cx.out`, `cx.stdin`, and the question,
before any mutation, and returns its `Err` as the ending. There are two shapes, depending on which side decides whether
to ask:

- The command file decides: it calls one read-only domain entry, shows what will change, asks, then calls the entry that
  changes. Copy `prune` (`prune::survey`, then `prune::prune`).
- The domain entry decides, because selecting, asking, and changing form one call: the file hands it a closure that
  writes what is about to happen through `output::Results` and asks. The entry calls it after selecting and before
  changing anything. Copy `env destroy`. The closure and the event sink both write stdout, so the file holds the handle
  once and each borrows it only while it writes.

## Interrupts

By default a command leaves the interrupt alone, and the binary's handler ends the process at once. A command defers
with `cx.interrupts.defer()` only around work it must see to the end: a child it must outlive, provider calls, or a wait
that ends on a noted interrupt. It calls `release` once that work is over, then reads `cx.interrupts.pending()`. If that
is true, the invocation ends; nothing clears it. A loop that outlives every child may also read `pending()` while
deferred, and reads it again after releasing.

A program-port call given `interrupts` defers around its child for you, but you still read `pending()` afterwards. A
domain entry that defers on its command's behalf reads `pending()` itself, and then its command file touches no
`Interrupts`. The service entries work that way. `provision::run` defers around the whole run, so an interrupted run
starts nothing new and still closes every phase.

## Topic, help, and group

A visible command adds its topic at `crates/core/topics/<path>.md`, with the command path joined by `/` as its id (for
example `env/index`), and adds a reference to that topic from its group's topic, or from `root` for a top-level command.
The build refuses a topic that `root` does not reach, and unit tests in `topics.rs` fail for a visible command or group
that has no topic. Hidden commands and aliases need no topic. Copy a sibling's front matter.

A top-level command shows under "Commands" in root help unless you add it to a purpose heading in `CATEGORIES` of
`crates/core/src/parse/help.rs`.

A new group is a directory under `commands/`. Add it to `GROUPS` in both `crates/core/build/discover.rs` and
`crates/core/src/groups.rs`; a test checks that the two lists agree. `groups.rs` also holds the group's help text and
whether the group may have its own runnable command, as `provision` does. Add the group's topic, with the group's name
as its id, referenced from `root`.

## Tests and formatting

Unit tests of the argument mapping go in the command file. A component test of its in-process behaviour goes in
`crates/core/tests/<group>_<name>.rs`, run through `crates/core/tests/support/in_process.rs`.
[testing.md](../standards/testing.md) has the tiers.

Only generated code declares command files, so `cargo fmt` does not reach them. Format with `cargo dev fmt`; see
[development.md](../tooling/development.md).
