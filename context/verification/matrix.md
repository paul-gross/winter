# Verifiability matrix

The verification methods available for this repository: the concrete ways a change to it is shown correct. Its shape is
owned by `canon:verifiability-matrix`, and its scope is `workspace`.

An id is stable. A row is added, never renamed or reused, and a row exists only when its command exists and exits 0 on a
clean checkout.

## Commands

Run from the repository root, after the bootstrap of [development.md](../tooling/development.md#bootstrap).

| Method                      | Command                                          | Proves                                                                          | Use when                                                   |
| --------------------------- | ------------------------------------------------ | ------------------------------------------------------------------------------- | ---------------------------------------------------------- |
| `workspace:unit-test`       | `cargo test -p winter-workspace-core --lib`      | Pure rules, isolated file-port tests, and mechanical OS-host clock, sleep, and OS-name checks. | The rule has no external input, or exercises a documented unit-tier exception; provider/domain time stays scripted. |
| `workspace:component-test`  | `cargo test -p winter-workspace-core --test '*'` | Library behaviour against fixture workspaces and direct program-adapter and OS-host behaviour under the isolated-tree policy. | The behaviour reads or writes files or git state, or exercises an adapter, including owned-child checks under the named OS-host/program-port exception. |
| `workspace:executable-test` | `cargo test -p winter-workspace --tests`         | Process-level contract: streams, exit code, environment.                        | The claim is about the process, not the library.           |
| `workspace:architecture`    | `cargo test -p winter-workspace-dev`             | Package edges, library output rules, context-tree rules, workflow and aliases.  | The change adds a package, an edge, or a context document. |
| `workspace:slice-gate`      | `cargo dev gate slice`                           | Formatting, lints, and every test but the recorded scenarios pass.              | Always, before handing a change over.                      |
| `workspace:full-gate`       | `cargo dev gate full`                            | The branch agrees with every recorded scenario.                                 | Before a merge and before a release.                       |
| `workspace:scenario`        | `cargo scenarios`                                | Equality with the recorded reference in exit code, JSON, and state.             | The behaviour exists in the reference tool.                |

A test file narrower than a row is selected with `--test <subject>` in place of `--test '*'`, or of `--tests` in the
`workspace:executable-test` row. That row does not select the recorded-scenario target, which belongs to the full gate.
The OS-host component target reserves a reaped child's numeric PID through an owned, stopped process-group member
for its direct post-reap probe; no user or PID namespace is needed.

[testing.md](../standards/testing.md#tiers) describes the tiers behind the first three rows, and
[development.md](../tooling/development.md#the-gates) the steps of the two gates.

## Manual testing

The gates and registration exercises cannot be tests of the tree they change; the interrupt exercise needs SIGINT sent
to the running binary, which [no test sends](../standards/testing.md#what-a-test-never-does). Repository removal also has
a manual exercise of configuration refusal and checkout preservation. Runtime exercises run in a scratch copy or scratch
workspace under a temporary directory, never in the checkout itself. The provider-context and hook-context probes only
read the checkout.
A method that starts the built binary starts it by its path,
as [development.md](../tooling/development.md#running-the-built-binary) says.

The scratch copy needs a git directory of its own for the checks of its `git status`. A clone of the
checkout with the change under test applied has one. A plain copy does not when the checkout is a git worktree: its
`.git` is then a file that points back to the original repository.

### `workspace:manual-hook-context`

Checks whether a cold agent discovers and follows lifecycle-hook ownership and isolated script-test guidance.
Use when changing those boundaries or their context. This is a read-only context exercise, not runtime verification.

**Setup.** The evaluator runs this read-only method using
[cold-evaluation.md](./cold-evaluation.md#hook-context). Sampled agents must not read that file; its setup defines the
file-access restriction. The matrix remains available to them as ordinary verification guidance.

**Success.** The evaluator applies that scenario's rubric and retains its required evidence and separate verdicts.

### `workspace:manual-provider-context`

Checks whether a cold agent finds and follows the service-provider boundaries, composition guidance, and test policy.
Use when changing those boundaries or their context. These are read-only probes, not runtime verification.

**Setup.** The evaluator runs these read-only probes using
[cold-evaluation.md](./cold-evaluation.md#provider-context), with its file-access restriction for sampled agents.

**Success.** The evaluator applies those scenarios' rubrics and retains their required evidence and separate verdicts.

### `workspace:manual-gates`

Exercises the gates' own failure behaviour, which cannot be a test of the suite the gates run. Use it when a change
touches the gate driver, a Cargo alias, or the manifest entry of the scenario target.

**Setup.** Make a scratch copy of the checkout under a temporary directory, where no directory at or above the copy
holds a `.winter/config.toml`, as the built-binary rule of [AGENTS.md](../../AGENTS.md#standing-rules) has it, and work
only there. Inject one fault, run the command the table names, record the result, and restore the copy before the next
fault. A library source is any file under `crates/core/src/`.

| Fault                                                                                  | Command                | Expected                                                          |
| -------------------------------------------------------------------------------------- | ---------------------- | ----------------------------------------------------------------- |
| A mis-indented line in a library source                                                | `cargo dev gate slice` | Exit 1; the summary names `fmt`.                                  |
| An unused `let` binding in a library source                                            | `cargo dev gate slice` | Exit 1; the summary names `clippy`.                               |
| `let _x = 1u8.clone();` in a library source                                            | `cargo dev gate slice` | Exit 1; the summary names `clippy`.                               |
| A new unit test in a library source whose body is `assert_eq!(std::process::id(), 0);` | `cargo dev gate slice` | Exit 1; the summary names `test`, and neither `fmt` nor `clippy`. |
| An empty directory `scenarios/x-y/z/` at the repository root                           | `cargo scenarios`      | Exit 1; the output names the directory.                           |
| The same empty directory                                                               | `cargo dev gate full`  | Exit 1; the summary names `scenarios`.                            |
| The same empty directory                                                               | `cargo dev gate slice` | Exit 0.                                                           |

**Success.** Each run ends with the stated exit and summary, every later step still ran, and `git status` of the scratch
copy shows only the injected edit. The empty directory adds no tracked file, so there `git status` shows nothing.

The second and third faults differ in kind: the unused binding is a compiler warning and the needless `clone` a Clippy
warning, and the `clippy` step denies both.

The fourth fault fails when the test runs and at no other step. A process id is never 0, and the condition is not a
constant, so the `clippy` step, which lints test code as well, reports nothing about it. An assertion on a constant,
such as `assert!(false)`, would fail the `clippy` step too and is not used.

The last fault needs no edit to the scenario target, which fails on a scenario directory it cannot replay; an empty one
is such a directory.

### `workspace:manual-init`

Exercises workspace creation through the built binary. Use it when a change touches the creation of a workspace: the
`init` command, its module or topic, or the agent files it places.

**Setup.** Build with `cargo build --workspace --locked`. Use a fresh temporary directory outside any real workspace;
verify that no ancestor holds `.winter/config.toml`. Create an empty `workspace` directory beneath it. From it run the
absolute path to `target/debug/winter-workspace init --json` with `OTEL_SDK_DISABLED=true`: expect exit 0, the created
statuses, and only `.winter/config.toml`, `AGENTS.md`, and `CLAUDE.md`. Read the config and the agent files; the config
pins the binary's version, the agent file contains the safety block, and the shim imports it. Run init again: expect
exit 1, no stdout, an already-initialized diagnostic, and all three files unchanged. Run `context init` and check its
guidance.

**Success.** Both exits, streams, files, and the guidance match these observations.

### `workspace:manual-env`

Exercises shell exports and failure handling for environment inspection through the built binary. Use it when
changing `env`, its shell renderer, scope computation, or served guidance. Automated coverage remains in the component
and executable tiers; SIGINT is manual only. This Linux/Bash method also needs GNU `timeout`, `setsid`, and `ps`.
No service or remote is needed. Complete the feature environment's provision step before building there.

**Verification plan.**

Use the whole procedure below when verifying shell exports and failure handling, not only the successful export
commands. When access is read-only, return an actionable plan for a later authorized run even if the request says
“verify”: describe the steps below, their expected observations, and the evidence to retain. State that runtime
verification is not performed; do not stop at that limitation or merely name this method. Planning does not authorize
building, creating fixtures, running commands, or signalling processes. The shell blocks supply the fixture and
supervisor, rather than leaving either to be improvised.

1. [Prepare the fixture](#environment-inspection-setup). Build in the provisioned checkout and resolve the binary to
   an absolute path before changing directory. Check the scratch base and **every ancestor through `/`** for
   `.winter/config.toml`, `.git` (file or directory), and bare-repository markers `HEAD`, `objects`, `refs`.
   Create a fresh tree only after that check; invoke the binary only from its fixture workspace.
2. Name the fixture placement in the verification plan: `ws=$tree/workspace` and `evidence=$tree/evidence` are
   **siblings**, not evidence nested in the workspace. Streams, statuses, lookup markers, and snapshots go in
   `evidence/` so they cannot change the workspace being observed. Use the setup's `pin` environment and `run`
   wrapper for ordinary invocations.
   Bound invocations with `timeout -k 2s 15s`; a timeout is a failed exercise, not an expected refusal.
   Compare the before/after workspace snapshots for every case, including failures.
3. [Check export values](#environment-inspection-export-values) in a clean, non-login Bash, sourcing only inspected
   fixture output. Write the special-character value with `printf "%s"` to a file and use `cmp` against the expected
   bytes, including its trailing newline; command substitution would hide a lost newline.
4. [Check failures](#environment-inspection-failures) with one fault at a time and restore the baseline between cases.
   Capture `exports=$(…)`, immediately save `status=$?`, retain both, and evaluate exports only when that saved
   status is zero. Never use `eval "$(…)"` as the producer's success check.
5. [Interrupt the owned fixture session](#environment-inspection-interrupt) using the supplied supervisor, not a
   live process or an arbitrary PID. Keep its leader reserved, verify its start identity, SID and PGID before signalling
   the owned group, and bound readiness and exit waits. Require exit 1, zero stdout bytes, exactly `aborted\n`,
   and no session members other than the reserved leader or lookup-group survivors (including zombies). Release and
   reap only after those checks, then take and compare the final workspace snapshot; it must be unchanged. Never signal
   a released ID or the separate lookup group. On failure use only the ownership-checked cleanup, retain the tree, and
   report survivors. Restore the fast lookup and verify recovery.
6. [Inspect served guidance](#environment-inspection-guidance) through root/env help and root/env context topics.
   Check the stated shell-consumption and terminal policies against the exercise, and perform registration separately
   in its own disposable checkout.
7. [Retain evidence and clean up](#environment-inspection-evidence) only after all processes are gone. Report observed
   results separately from proposed or blocked checks.

<a id="environment-inspection-setup"></a>

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run.
Run from the checkout after bootstrap, keeping the same Bash shell throughout. Do not enable `set -e`;
expected failures need captured statuses. Check setup commands succeed. The scratch root below is checked all the way
to `/`, including Git markers, before any product invocation. Never substitute the live workspace for a fixture.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace) || exit 1
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}") || exit 1
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-env.XXXXXX") || exit 1
ws=$tree/workspace; evidence=$tree/evidence
mkdir -p "$ws/.winter" "$ws/nested" "$evidence" "$tree"/{home/.config,cache,tmp,bin,git-template}
pin=(env -i "PATH=$tree/bin:/usr/bin:/bin" "HOME=$tree/home"
  "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache" "TMPDIR=$tree/tmp"
  GIT_CONFIG_NOSYSTEM=1 "GIT_CONFIG_GLOBAL=/dev/null" "GIT_TEMPLATE_DIR=$tree/git-template"
  "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  TZ=UTC LC_ALL=C.UTF-8 LANG=C.UTF-8 NO_COLOR=1 TERM=dumb COLUMNS=80 LINES=24
  OTEL_SDK_DISABLED=true)
cat >"$ws/.winter/config.toml" <<'TOML'
base_port = 5000
ports_per_env = 10
envs_per_workspace = 30
env_aliases = ["alpha"]
service_prefix = "shared"
[env.workspace.vars]
COMMON = "workspace"
EMPTY = ""
LAYER = "workspace"
BYTES = "quote ' double \" dollar $ backslash \\ tab\tline\nlast\n"
TOKEN = { command = "env-probe" }
[env.feature.vars]
LAYER = "feature"
NEXT_PORT = "${WINTER_PORT_BASE+1}"
[env.alpha.vars]
LAYER = "named"
TOML
printf 'service_prefix = "local"\n' >"$ws/.winter/config.local.toml"
printf '[env_index]\nalpha = 1\nbeta = 3\n' >"$ws/.winter/state.toml"
cat >"$tree/bin/env-probe" <<SH
#!/bin/sh
printf 'called\n' >>'$evidence/lookup.calls'
printf 'resolved'
SH
chmod +x "$tree/bin/env-probe"
cp "$ws/.winter/config.toml" "$evidence/config.good"
cp "$ws/.winter/state.toml" "$evidence/state.good"
snapshot() {
  (cd "$ws" && find . -printf '%y %p %l\n' | sort
   cd "$ws" && find . -type f -print0 | sort -z | xargs -0 -r sha256sum
   cd "$ws" && find . -type f -printf '%p %i %s %T@ %C@\n' | sort)
}
run() {
  local label=$1; shift
  snapshot >"$evidence/$label.before"
  (cd "$ws/nested" && "${pin[@]}" timeout -k 2s 15s "$binary" "$@") \
    >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
  snapshot >"$evidence/$label.after"
  cmp "$evidence/$label.before" "$evidence/$label.after"
}
run workspace env workspace
run alpha env alpha
run beta env beta
test ! -e "$evidence/lookup.calls"
run resolved env alpha --resolve
printf 'called\n' | cmp - "$evidence/lookup.calls"
```

Every comparison must pass, including later failures: no state allocation, lock, logs, directories, or file rewrites.

<a id="environment-inspection-export-values"></a>

**Export values.**

Timeout exits 124/137 are exercise failures, never expected product exits. The four runs exit 0 with empty stderr and
only shell `export` statements on stdout. Inspect the output, then source only these trusted fixture exports in a clean
shell to check their values:

```bash
for scope in workspace alpha beta resolved; do
  "${pin[@]}" bash --noprofile --norc -c '
    source "$1" || exit 1
    test "$COMMON" = workspace && test "$WINTER_SERVICE_PREFIX" = local &&
      test "${EMPTY+x}" = x && test "$EMPTY" = "" || exit 1
    case "$2" in
      workspace) test "$WINTER_ENV" = workspace && test "$WINTER_ENV_INDEX" = 0 &&
                 test "${WINTER_PORT_BASE+x}" != x && test "$LAYER" = workspace ;;
      alpha|resolved) test "$WINTER_ENV" = alpha && test "$WINTER_ENV_INDEX" = 1 &&
                      test "$WINTER_PORT_BASE" = 5010 && test "$NEXT_PORT" = 5011 &&
                      test "$LAYER" = named ;;
      beta) test "$WINTER_ENV" = beta && test "$WINTER_ENV_INDEX" = 3 &&
            test "$WINTER_PORT_BASE" = 5030 && test "$NEXT_PORT" = 5031 &&
            test "$LAYER" = feature ;;
    esac || exit 1
    test "$WINTER_WORKSPACE_PORT_BASE" = 5000 || exit 1
    if test "$2" = resolved; then test "$TOKEN" = resolved
    else test "$TOKEN" = "<unresolved:command>"; fi || exit 1
    printf "%s" "$BYTES" >"$3"
  ' bash "$evidence/$scope.stdout" "$scope" "$evidence/$scope.bytes"
  printf '%s\n' "$?" >"$evidence/$scope.source-exit"
done
printf 'quote '\'' double " dollar $ backslash \\ tab\tline\nlast\n' >"$evidence/bytes.expected"
for scope in workspace alpha beta resolved; do
  cmp "$evidence/bytes.expected" "$evidence/$scope.bytes"
done
```

All source exits and comparisons are 0. The trailing newline inside `BYTES` survives; do not compare it using command
substitution, which strips trailing newlines. No inherited variable or login profile participates.

Check local-band replacement independently, then restore the local baseline:

```bash
cat >>"$ws/.winter/config.local.toml" <<'TOML'
[env.feature.vars]
LOCAL_ONLY = "local-band"
TOML
run local-band env beta
"${pin[@]}" bash --noprofile --norc -c '
  source "$1" && test "$LOCAL_ONLY" = local-band && test "$LAYER" = workspace &&
    test "${NEXT_PORT+x}" != x
' bash "$evidence/local-band.stdout"
printf '%s\n' "$?" >"$evidence/local-band.source-exit"
printf 'service_prefix = "local"\n' >"$ws/.winter/config.local.toml"
```

Both exits are 0: the local feature band replaces, rather than recursively merges, the shared feature band.

<a id="environment-inspection-failures"></a>

**Failures and read-only inspection.** Run these in order, restoring the baseline between faults:

```bash
mkdir "$ws/missing"                 # A directory alone does not register a scope.
run unknown env missing
run missing-argument env
run json-refused env workspace --json
printf 'not valid [\n' >"$ws/.winter/config.toml"
run malformed-config env workspace
cp "$evidence/config.good" "$ws/.winter/config.toml"
printf '[\n' >"$ws/.winter/state.toml"
run malformed-state env workspace
cp "$evidence/state.good" "$ws/.winter/state.toml"
printf '[env_index]\nalpha = 0\n' >"$ws/.winter/state.toml"
run invalid-index env alpha --resolve
printf '[env_index]\nalpha = 2\n' >"$ws/.winter/state.toml"
run buffer-index env alpha --resolve
cp "$evidence/state.good" "$ws/.winter/state.toml"
rm "$ws/.winter/state.toml"
run no-state-workspace env workspace
run unallocated-alias env alpha
cp "$evidence/state.good" "$ws/.winter/state.toml"
cat >"$tree/bin/env-probe" <<'SH'
#!/bin/sh
printf 'fixture-secret-output\n'
printf 'fixture-secret-error\n' >&2
exit 7
SH
chmod +x "$tree/bin/env-probe"
run lookup-failed env alpha --resolve
# Capture the assignment's status, not eval's status or a following printf's.
(cd "$ws/nested" && "${pin[@]}" bash --noprofile --norc -c '
  exports=$(timeout -k 2s 15s "$1" env missing 2>"$2/assignment.stderr")
  status=$?
  printf "%s\n" "$status" >"$2/assignment.exit"
  printf "%s" "$exports" >"$2/assignment.stdout"
  if test "$status" = 0; then eval "$exports"; fi
' bash "$binary" "$evidence")
cat >"$ws/.winter/config.toml" <<'TOML'
[env.workspace.vars]
A = "${MISSING}"
TOML
run unresolved env workspace
cp "$evidence/config.good" "$ws/.winter/config.toml"
```

- `unknown`, `malformed-config`, `malformed-state`, `invalid-index`, `buffer-index`, `unallocated-alias`, `lookup-failed`, `assignment`,
  and `unresolved` exit 1, emit zero stdout bytes, and explain the refusal on stderr. Lookup failure identifies `TOKEN`
  and exit 7. Its diagnostic includes the command and `fixture-secret-error`; stdout's `fixture-secret-output` is
  absent. This is fixture-only evidence: real failing lookups can expose secrets through stderr.
- `missing-argument` and `json-refused` exit 2 with usage diagnostics and no stdout. JSON is not a supported output mode.
- `no-state-workspace` exits 0 and does not create state. An alias without a recorded index is still unknown.
- The directory-only unknown scope's assignment exits 1 even though its captured text is empty. `eval "$(…)"` alone is not a safe success check:
  `eval` of empty text can return 0 after the producer failed.
- All per-run snapshots compare equal. The fixture edits between runs are intentional and excluded from each comparison.

<a id="environment-inspection-interrupt"></a>

**Interrupt a slow lookup.** The lookup marks readiness outside the workspace, then blocks. A manual Bash supervisor
reserves its own session/group ID until explicitly released; the product runs as its foreground child with normal SIGINT
disposition. It verifies ownership before signalling, bounds readiness and exit waits, and never signals a released ID.
This is not an automated test. Keep the evidence on any failure.

```bash
cat >"$tree/bin/env-probe" <<SH
#!/bin/sh
sleep 300 &
printf '%s\n' "\$!" >'$evidence/interrupt.descendant'
printf '%s\n' "\$\$" >'$evidence/interrupt.ready'
wait
SH
chmod +x "$tree/bin/env-probe"
snapshot >"$evidence/interrupt.before"
cat >"$tree/interrupt.sh" <<'SH'
#!/bin/bash
binary=$1 ws=$2 evidence=$3
trap ':' INT
cd "$ws" || exit 1
printf '%s\n' "$$" >"$evidence/interrupt.leader"
"$binary" env alpha --resolve >"$evidence/interrupt.stdout" 2>"$evidence/interrupt.stderr"
printf '%s\n' "$?" >"$evidence/interrupt.exit"
IFS= read -r release <"$evidence/interrupt.release"
SH
mkfifo "$evidence/interrupt.release"
exec {release_fd}<>"$evidence/interrupt.release"
set -m
"${pin[@]}" setsid --fork --wait bash "$tree/interrupt.sh" "$binary" "$ws/nested" "$evidence" \
  {release_fd}>&- &
launcher=$!
set +m
group= leader_start= lookup_pid= lookup_start=
bounded() {
  local deadline=$((SECONDS+$1)); shift
  until "$@"; do
    test "$SECONDS" -lt "$deadline" || { echo 'Deadline exceeded; retain tree' >&2; return 1; }
    sleep .05
  done
}
start_time() { awk '{print $22}' "/proc/$1/stat" 2>/dev/null; }
owned_group() {
  test -n "$group" && test "$group" -gt 1 &&
  test "$(start_time "$group")" = "$leader_start" &&
  test "$(ps -o sid= -p "$group" | tr -d ' ')" = "$group" &&
  test "$(ps -o pgid= -p "$group" | tr -d ' ')" = "$group" &&
  test "$group" != "$(ps -o pgid= -p "$$" | tr -d ' ')"
}
no_members() {
  ! ps -eo pid=,sid= | awk -v g="$reserved_group" '$2 == g && $1 != g {found=1} END {exit !found}'
}
lookup_gone() { test -n "$lookup_start" && test "$(start_time "$lookup_pid")" != "$lookup_start"; }
lookup_group_gone() {
  ! ps -eo pgid= | awk -v g="$lookup_pid" '$1 == g {found=1} END {exit !found}'
}
launcher_done() { ! ps -o stat= -p "$launcher" | grep -q '^[[:space:]]*[^Z[:space:]]'; }
supervise() {
  bounded 30 test -s "$evidence/interrupt.leader" || return 1
  group=$(cat "$evidence/interrupt.leader"); reserved_group=$group
  leader_start=$(start_time "$group")
  test -n "$leader_start" || return 1
  bounded 30 test -s "$evidence/interrupt.ready" || return 1
  lookup_pid=$(cat "$evidence/interrupt.ready")
  lookup_start=$(start_time "$lookup_pid")
  test -n "$lookup_start" || return 1
  test "$(ps -o pgid= -p "$lookup_pid" | tr -d ' ')" = "$lookup_pid" || return 1
  descendant=$(cat "$evidence/interrupt.descendant")
  test "$(ps -o pgid= -p "$descendant" | tr -d ' ')" = "$lookup_pid" || return 1
  ps -eo pid=,ppid=,pgid=,sid=,stat= >"$evidence/interrupt.processes.before"
  owned_group && kill -INT -- "-$group" || return 1
  bounded 10 test -s "$evidence/interrupt.exit" || return 1
  test "$(cat "$evidence/interrupt.exit")" = 1 && test ! -s "$evidence/interrupt.stdout" || return 1
  printf 'aborted\n' | cmp - "$evidence/interrupt.stderr" || return 1
  bounded 10 no_members && bounded 10 lookup_gone && bounded 10 lookup_group_gone || return 1
  ps -eo pid=,ppid=,pgid=,sid=,stat= >"$evidence/interrupt.processes"
  printf 'release\n' >&"$release_fd"
  group=                         # Never signal this ID after releasing its reserved leader.
  bounded 10 launcher_done || return 1
  wait "$launcher"
}
supervise
status=$?
printf '%s\n' "$status" >"$evidence/supervisor.exit"
if test "$status" != 0; then
  if owned_group; then
    kill -KILL -- "-$group"
    group=                       # One cleanup signal while ownership is held, never a reused ID.
    if bounded 10 launcher_done; then wait "$launcher"; fi
    bounded 10 no_members
    if test -n "$lookup_start"; then bounded 10 lookup_gone; bounded 10 lookup_group_gone; fi
  fi
  echo 'Interrupt exercise failed; retain tree and report survivors' >&2
fi
exec {release_fd}>&-
snapshot >"$evidence/interrupt.after"
cmp "$evidence/interrupt.before" "$evidence/interrupt.after"
```

Require supervisor exit 0, product exit 1, no stdout, exactly `aborted\n` on stderr, unchanged snapshot, and no remaining
session member or lookup-group member, including the benign `sleep` descendant and zombies. The separate headless
lookup group is inspected, never signalled by the exercise: the product must clean it up. Missing readiness, a deadline,
or a survivor fails the exercise. Never signal `0`, `-1`, a process name,
or a lookup's separate unreserved group. If failure cleanup leaves that lookup alive, retain the tree and report it;
the fixture's `sleep 300` bounds its lifetime, but its survival is not a pass. Restore a fast lookup and require exit 0
and empty stderr:

```bash
printf '#!/bin/sh\nprintf resolved\n' >"$tree/bin/env-probe"
chmod +x "$tree/bin/env-probe"
run recovered env alpha --resolve
```

<a id="environment-inspection-guidance"></a>

**Discovery and guidance.**

```bash
run root-help --help
run env-help env --help
run root-topic context
run env-topic context env
```

All exit 0. Root help exposes `env`; its help shows the required scope and `--resolve`. The root topic links to
`context env`. Follow that link and check the topic explains:

- Safe shell consumption, lookup masking/resolution, read-only state and failure behavior.
- The `--resolve` warning that real values, including secrets, are printed.
- The shell's own `$NAME` expansion, distinct from template substitution.
- Both terminal policies: with a controlling terminal lookups share Winter's group and may prompt; without one each
  lookup leads a group that timeout or interruption kills whole.

It must not claim JSON or an unsupported command form. Run
`workspace:manual-registration` separately in its own disposable scratch checkout, retaining its own build/discovery
evidence; printing env exports does not prove registration failure behavior.

**Cold routing probe.** The evaluator runs and scores the separate read-only probe using
[cold-evaluation.md](./cold-evaluation.md#environment-routing), with its file-access restriction for sampled agents.

<a id="environment-inspection-evidence"></a>

**Success.** Retain exits, streams, source-value comparisons, snapshots, guidance observations, and the cold
probe's reached/behaved results. After all processes are confirmed gone, archive `evidence/` outside `$tree`, record that
destination, then remove only the exact fresh directory:
`case "$tree" in "$base"/manual-env.*) rm -rf -- "$tree";; *) echo 'Refusing cleanup';; esac`.
On failure retain the tree and report the failed observation; never remove files beneath a still-running process.

### `workspace:manual-agents`

Exercises agent model and effort inspection through the built binary. Use when changing `agents`, its resolution,
rendering, extension discovery, configuration, or served guidance. No network, service, or real extensions are needed.
Complete the feature environment's provision step before building. This Linux/Bash procedure requires GNU coreutils
and Python 3, including its PTY support.

**Read-only planning.** If execution is not authorized, propose the fixture, invocations, expected results and evidence
below without building, creating files or running the binary. State that runtime verification is not performed, and
provide an actionable plan rather than merely naming this method. Reading the procedure is not runtime success.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds `.winter/config.toml`.
Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run.
After bootstrap, build with `cargo build --workspace --locked` in the provisioned checkout and
resolve `target/debug/winter-workspace` to an absolute path. Export `BLIZZARD_TMPDIR` as an existing lease scratch
directory. Save the following block as `manual-agents.sh` in scratch and run
`bash "$BLIZZARD_TMPDIR/manual-agents.sh" "$(realpath target/debug/winter-workspace)"` from the checkout.
The script checks the canonical scratch base and every ancestor through `/` for git file/directory, dangling git or
config symlinks, bare-repository markers, and workspace configuration before creating a fresh tree. It constructs fresh
shared and local config and extension files, uses `env -i`, bounds each product invocation, and executes only from the
nested fixture. `workspace/` and `evidence/` are siblings; input copies, arguments, cwd, statuses, separate streams and
before/after workspace snapshots of names, links, file bytes and metadata go under `evidence/`, never in the workspace.
Intentional fixture edits happen between snapshots, never during an invocation. No invocation may mutate its input,
including failures and help/topic runs: no generated files, state, lock, logs or rewrites. Never use a real workspace.
Timeouts are failures, not expected refusals.

```bash
#!/usr/bin/env bash
# Prepared fixture, not a build. Usage: bash manual-agents.sh /absolute/path/to/winter-workspace
# Use only a binary built in a provisioned feature environment. Retains the entire tree.
set -u
if [ "$#" -ne 1 ] || [[ $1 != /* ]] || [ ! -x "$1" ]; then
  echo "Supply the absolute path of the built winter-workspace executable" >&2; exit 2
fi
binary=$(realpath "$1") || exit 2
base=$(realpath "${BLIZZARD_TMPDIR:?export the lease scratch directory}") || exit 2
p=$base
while :; do
  if [ -e "$p/.git" ] || [ -L "$p/.git" ] || [ -e "$p/.winter/config.toml" ] || [ -L "$p/.winter/config.toml" ] ||
    { [ -f "$p/HEAD" ] && [ -d "$p/objects" ] && [ -d "$p/refs" ]; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 2
  fi
  [ "$p" = / ] && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-agents.XXXXXX") || exit 2
ws=$tree/workspace
evidence=$tree/evidence
mkdir -p "$ws/.winter" "$ws/nested" "$ws/sample/agents/sub" "$evidence" \
  "$tree/home/.config" "$tree/cache" "$tree/tmp" "$tree/bin" "$tree/git-template" || exit 2
pin=(env -i "PATH=$tree/bin:/usr/bin:/bin" "HOME=$tree/home"
  "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache" "TMPDIR=$tree/tmp"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null "GIT_TEMPLATE_DIR=$tree/git-template"
  "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0 TZ=UTC LC_ALL=C.UTF-8 LANG=C.UTF-8
  NO_COLOR=1 TERM=dumb COLUMNS=80 LINES=24 OTEL_SDK_DISABLED=true)
cat >"$ws/.winter/config.toml" <<'EOF'
adopt_extensions = "winter"
[[standalone_repository]]
name = "sample"
path = "sample"
[model_tiers.custom]
claude = "custom-claude"
[agent_model_overrides]
missing = "sonnet"
[agent_model_overrides.beta.codex]
effort = "high"
EOF
cat >"$ws/.winter/config.local.toml" <<'EOF'
[model_tiers.opus]
codex = "local-opus-codex"
EOF
cat >"$ws/sample/winter-ext.toml" <<'EOF'
prefix = "fx"
agents_dir = "agents"
EOF
cat >"$ws/sample/agents/alpha.md" <<'EOF'
---
name: alpha
description: Alpha fixture
model: opus
claude:
  model: alpha-claude
---
Alpha body.
EOF
cat >"$ws/sample/agents/beta.md" <<'EOF'
---
name: beta
description: Beta fixture
model: sonnet
---
Beta body.
EOF
cp "$ws/.winter/config.toml" "$evidence/config.good"
cp "$ws/.winter/config.local.toml" "$evidence/local.good"
snapshot() {
  (cd "$ws" && find . -printf '%y %p %l\n' | LC_ALL=C sort
   cd "$ws" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum
   cd "$ws" && find . -type f -printf '%p %i %s %T@ %C@\n' | LC_ALL=C sort)
}
failed=0
run() {
  local label=$1 status; shift
  printf '%s\n' "$*" >"$evidence/$label.argv"
  printf '%s\n' "$ws/nested" >"$evidence/$label.cwd"
  mkdir "$evidence/$label.input" || exit 2
  cp -a "$ws/." "$evidence/$label.input/" || exit 2
  snapshot >"$evidence/$label.before" || exit 2
  (cd "$ws/nested" && "${pin[@]}" timeout -k 2s 15s "$binary" "$@") \
    >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  status=$?
  printf '%s\n' "$status" >"$evidence/$label.exit"
  snapshot >"$evidence/$label.after" || exit 2
  if ! cmp "$evidence/$label.before" "$evidence/$label.after" >"$evidence/$label.snapshot-diff"; then
    echo "FAIL $label: workspace changed" >&2; failed=1
  fi
  if [ "$status" -eq 124 ] || [ "$status" -eq 137 ]; then
    echo "FAIL $label: timeout or forced kill ($status)" >&2; failed=1
  fi
}
run baseline agents --json
run human agents
cat >"$ws/sample/agents/duplicate.md" <<'EOF'
---
name: alpha
description: Duplicate alpha
model: sonnet
---
EOF
run duplicate-json agents --json
run duplicate-human agents
rm "$ws/sample/agents/duplicate.md"
cat >"$ws/.winter/config.local.toml" <<'EOF'
[model_tiers.opus]
codex = "edited-opus-codex"
EOF
run edited agents --json
cp "$evidence/local.good" "$ws/.winter/config.local.toml"
run recovered agents --json
cat >"$ws/sample/agents/bad-tier.md" <<'EOF'
---
name: bad-tier
description: Unknown tier
model: unknown-fixture-tier
---
EOF
run bad-tier agents --json
rm "$ws/sample/agents/bad-tier.md"
cat >"$ws/sample/agents/bad-native.md" <<'EOF'
---
name: bad-native
description: Invalid codex native field
model: sonnet
codex:
  extra: null
---
EOF
run bad-native agents --json
rm "$ws/sample/agents/bad-native.md"
printf 'not frontmatter\n' >"$ws/sample/agents/broken.md"
run broken agents --json
rm "$ws/sample/agents/broken.md"
printf '\377\n' >"$ws/sample/agents/nonutf8.md"
run nonutf8 agents --json
rm "$ws/sample/agents/nonutf8.md"
printf 'ignored\n' >"$ws/sample/agents/README.md"
cp "$ws/sample/agents/alpha.md" "$ws/sample/agents/sub/gamma.md"
run ignored agents --json
rm "$ws/sample/agents/README.md" "$ws/sample/agents/sub/gamma.md"
# A tier-form override without a mapping is a per-harness failure, not a config failure.
cat >>"$ws/.winter/config.local.toml" <<'EOF'
[agent_model_overrides]
unmapped = "custom"
EOF
run unmapped agents --json
cp "$evidence/local.good" "$ws/.winter/config.local.toml"
printf 'adopt_extensions = "none"\n' >"$evidence/none-line"
{ cat "$evidence/none-line"; tail -n +2 "$evidence/config.good"; } >"$ws/.winter/config.toml"
run none-json agents --json
run none-human agents
cp "$evidence/config.good" "$ws/.winter/config.toml"
cat >>"$ws/.winter/config.toml" <<'EOF'
[model_tiers.invalid]
unknown_vendor = "bad"
EOF
run invalid-config agents --json
cp "$evidence/config.good" "$ws/.winter/config.toml"
run root-help --help
run agents-help agents --help
run root-topic context
run agents-topic context agents
# A PTY on stdout checks terminal styling while stderr remains separately captured.
printf -v terminal_command '%q agents' "$binary"
snapshot >"$evidence/terminal.before"
printf '%s\n' "$ws/nested" >"$evidence/terminal.cwd"
printf '%s\n' "$terminal_command" >"$evidence/terminal.argv"
mkdir "$evidence/terminal.input"
cp -a "$ws/." "$evidence/terminal.input/"
(cd "$ws/nested" && "${pin[@]}" timeout -k 2s 15s python3 -c '
import errno, os, pty, subprocess, sys
master, slave = pty.openpty()
child = subprocess.Popen([sys.argv[1], "agents"], stdin=subprocess.DEVNULL, stdout=slave, stderr=subprocess.PIPE)
os.close(slave)
while True:
    try:
        data = os.read(master, 65536)
    except OSError as e:
        if e.errno == errno.EIO: break
        raise
    if not data: break
    sys.stdout.buffer.write(data)
os.close(master)
sys.stderr.buffer.write(child.stderr.read())
sys.exit(child.wait())
' "$binary") \
  >"$evidence/terminal.stdout" 2>"$evidence/terminal.stderr"
status=$?
printf '%s\n' "$status" >"$evidence/terminal.exit"
snapshot >"$evidence/terminal.after"
cmp "$evidence/terminal.before" "$evidence/terminal.after" >"$evidence/terminal.snapshot-diff" || failed=1
if [ "$status" -eq 124 ] || [ "$status" -eq 137 ]; then failed=1; fi
# Assertions save both machine results and actionable diagnostics, independent of human layout.
python3 - "$evidence" >"$evidence/checks.txt" 2>&1 <<'PY'
import json, pathlib, sys
e = pathlib.Path(sys.argv[1])
failures = []
def check(ok, text):
    print(("PASS " if ok else "FAIL ") + text)
    if not ok: failures.append(text)
def out(n, ext): return (e / (n + "." + ext)).read_text(errors="replace")
def doc(n):
    raw = out(n, "stdout")
    try:
        value = json.loads(raw)
        check(raw.endswith("\n") and raw.count("\n") == 1 and isinstance(value, dict), n + " single JSON line")
        return value
    except Exception as exc:
        check(False, n + " JSON: " + str(exc)); return {}
for name, expected in [("baseline",0),("human",0),("duplicate-json",0),("duplicate-human",0),
                       ("edited",0),("recovered",0),("bad-tier",0),("bad-native",0),
                       ("broken",0),("nonutf8",0),("ignored",0),("unmapped",0),("terminal",0),("none-json",0),
                       ("none-human",0),("invalid-config",1),("root-help",0),
                       ("agents-help",0),("root-topic",0),("agents-topic",0)]:
    check(out(name,"exit").strip() == str(expected), name + " exit " + str(expected))
check(not out("invalid-config","stdout"), "invalid config has empty stdout")
check(bool(out("invalid-config","stderr").strip()), "invalid config diagnostic")
d = doc("baseline")
try:
    tiers, overrides, agents = d["tiers"], d["agent_overrides"], d["agents"]
    labels = sorted(set(x["label"] for x in tiers))
    check([(x["label"],x["harness"]) for x in tiers] ==
          [(l,h) for l in labels for h in ("claude","codex","opencode")], "tier sorting and harness order")
    c = next(x for x in tiers if x["label"] == "custom" and x["harness"] == "codex")
    check(all(c[k] is None for k in ("code_default","tier_override","effective","effective_layer")), "unmapped tier cell")
    c = next(x for x in tiers if x["label"] == "opus" and x["harness"] == "codex")
    check(c["tier_override"] == {"value":"local-opus-codex","source":"config.local.toml"}, "local tier provenance")
    check([(x["harness"],x["agent"]) for x in agents] ==
          [(h,a) for h in ("claude","codex","opencode") for a in ("alpha","beta")], "agent walk and harness order")
    a = next(x for x in agents if x["agent"] == "alpha" and x["harness"] == "claude")
    check(a["installed_name"] == "fx-alpha" and a["model"]["effective"] == "alpha-claude"
          and a["model"]["effective_layer"] == "harness_block" and a["model"]["code_default"] is not None,
          "alpha harness block and lower layer")
    b = next(x for x in agents if x["agent"] == "beta" and x["harness"] == "codex")
    check(b["effort"]["effective"] == "high" and b["effort"]["effective_layer"] == "agent_override"
          and b["effort"]["agent_override"]["source"] == "config.toml"
          and b["model"]["effective_layer"] == "code_default", "beta effort-only override")
    check(a["effort"]["effective"] is None and a["effort"]["effective_layer"] == "inherited", "inherited effort")
    check([x["agent"] for x in overrides] == sorted(x["agent"] for x in overrides), "override sorting")
    check(not next(x for x in overrides if x["agent"] == "missing")["matches_installed"], "unmatched override")
except (KeyError, StopIteration, TypeError) as exc: check(False, "baseline fields: " + repr(exc))
check("missing" in out("human","stderr") and "unmatched" in out("human","stderr").lower()
      or "missing" in out("human","stderr") and "matching no installed agent" in out("human","stderr").lower(),
      "human unmatched warning")
check("matching no installed agent" not in out("baseline","stderr").lower(), "JSON omits human unmatched warning")
try:
    f = doc("bad-tier")
    bad = [x for x in f["agents"] if x["agent"] == "bad-tier"]
    check(len(bad) == 3 and all(x["model"] is None and x["effort"] is None and
          "unknown-fixture-tier" in x["error"] for x in bad), "unknown tier isolated to three cells")
    n = [x for x in doc("bad-native")["agents"] if x["agent"] == "bad-native"]
    check(len(n) == 3 and next(x for x in n if x["harness"] == "codex")["error"] is not None
          and all(x["error"] is None for x in n if x["harness"] != "codex"), "native codex failure isolated")
    u = next(x for x in doc("unmapped")["agent_overrides"] if x["agent"] == "unmapped")
    check(u["harnesses"]["codex"]["error"] is not None, "unmapped override error")
    check("unmapped" in out("unmapped","stderr"), "unmapped override emits warning")
    check(all(x["agent"] not in ("gamma","README") for x in doc("ignored")["agents"]), "ignored files skipped")
    for case, filename in (("broken","broken.md"),("nonutf8","nonutf8.md")):
        check(all(x["agent"] != case for x in doc(case)["agents"]), case + " file skipped")
        err = out(case,"stderr")
        check(filename in err and "sample" in err, case + " warning names file and extension")
    dup = doc("duplicate-json")["agents"]
    check(all(sum(x["agent"] == "alpha" and x["harness"] == h for x in dup) == 2
              for h in ("claude","codex","opencode")), "duplicate JSON entries retained")
    human = out("duplicate-human","stdout")
    check(sum("alpha" in line and "sample" in line for line in human.splitlines()) == 1, "duplicate human row collapsed")
    def opus(n):
        return next(x for x in doc(n)["tiers"] if x["label"] == "opus" and x["harness"] == "codex")["effective"]
    check(opus("edited") == "edited-opus-codex" and opus("recovered") == "local-opus-codex",
          "local edit visible and recovery")
    check("alpha" in out("terminal","stdout") and "beta" in out("terminal","stdout"), "terminal transcript contains agents")
except (KeyError, StopIteration, TypeError) as exc: check(False, "fault fields: " + repr(exc))
n = doc("none-json")
try:
    check(n["agents"] == [] and all(not x["matches_installed"] for x in n["agent_overrides"]), "none adoption")
except (KeyError, TypeError) as exc: check(False, "none fields: " + repr(exc))
check("(no installed agents)" in out("none-human","stdout"), "none human layout")
check("agents" in out("root-help","stdout"), "root help exposes agents")
check("--json" in out("agents-help","stdout"), "agents help exposes JSON")
check("agents" in out("root-topic","stdout"), "root topic links agents")
topic = out("agents-topic","stdout").lower()
for word in ("model", "effort", "override", "agent"):
    check(word in topic, "topic mentions " + word)
print("MANUAL: inspect human tables, warning causes, topic layers/precedence, inherited effort, fields, failed cells and unmatched overrides.")
sys.exit(bool(failures))
PY
checks=$?
cat "$evidence/checks.txt"
printf 'Fixture and evidence retained: %s\n' "$tree"
if [ "$failed" -ne 0 ] || [ "$checks" -ne 0 ]; then exit 1; fi
echo "Automated checks passed; manual guidance and human-layout inspection still required."
```

**Expected results and manual observations.** Review `checks.txt`, all exits and streams, and every snapshot diff.
All invocations exit 0 except `invalid-config`, which exits 1 with empty stdout and a configuration diagnostic.
Per-agent and per-harness failures retain successful inspection results rather than failing the command. JSON is one
line with ordered tiers, harnesses, per-agent entries, override provenance, null inherited cells, and isolated errors.
Unknown tiers fail three agent cells; the invalid native field fails only Codex. Malformed frontmatter and invalid UTF-8
are skipped with warnings naming the file and extension. README and nested files are ignored. Duplicate JSON entries
remain, while the human row collapses. Local edits are visible immediately and restoring them restores the baseline.
Disabled adoption gives no installed agents; invalid configuration is a command failure. Check these against the
script's assertions, including the unmapped tier override and unmatched override.

Inspect human tables for legible columns, effective model and effort values, warning causes, unmatched overrides and
the collapsed duplicate row. Inspect help and both context topics for discoverability, precedence, layers, inherited
effort, JSON fields and failure guidance; keyword assertions alone do not prove that guidance correct. The ordinary
redirected runs and the Python PTY run both retain `NO_COLOR=1` and `TERM=dumb`. Inspect redirected JSON/human output
for no terminal escape sequences. The PTY attaches only product stdout to a terminal; product stderr is separately
piped and retained in `terminal.stderr`, not merged into `terminal.stdout`. Inspect terminal output for readable
tables and terminal styling, allowing PTY newline translation. Styling depends on the output stream being a terminal;
`NO_COLOR` and `TERM` do not disable it. This exercises terminal stdout, not an interactive controlling-terminal
session. Record these observations separately from the
script's automatic verdict.

Run `workspace:manual-registration` separately in its own disposable scratch checkout, retaining separate
discovery/build evidence; help checks here do not prove registration behavior. The evaluator runs and scores the
separate read-only cold probes using [cold-evaluation.md](./cold-evaluation.md#agent-inspection), with its file-access
restriction for sampled agents. Cold routing/behavior evidence is not runtime verification.

**Success.** All checks, manual observations, exits and unchanged per-invocation snapshots must agree.
Retain fixture inputs, command/cwd, streams, statuses, snapshots, terminal observations, registration evidence, and
cold-probe reached/behaved verdicts separately. The script retains the entire fresh tree; retain it on failure and
report the mismatch. Archive evidence outside the tree before any authorized cleanup, record that destination, and
remove only the exact fresh directory after confirming no process remains. Never remove a live workspace or files
beneath a running process. Distinguish proposed, blocked and actually observed results.

### `workspace:manual-registration`

Exercises command discovery: that the build picks up a new command file, and that the build script itself stops the
build, and the same for the topic sources. Use it when a change touches `crates/core/build.rs`, `crates/core/build/discover.rs`,
`crates/core/build/topics.rs`, `crates/core/topics/`,
`crates/core/src/registry.rs`, or `crates/core/src/parse.rs`.

**Setup.** Make a scratch copy of the checkout under a temporary directory, where no directory at or above the copy
holds a `.winter/config.toml`, as the built-binary rule of [AGENTS.md](../../AGENTS.md#standing-rules) has it, and work
only there. Run the cases in order.

1. Add `crates/core/src/commands/ws/probe.rs`. Its `REGISTRATION` is a `Registration::Command` whose `args` returns the
   node it is given and whose `run` returns `Termination::Success`. Then:
   - `cargo build --workspace --locked` exits 0.
   - `target/debug/winter-workspace ws probe` exits 0.
   - `target/debug/winter-workspace --help` lists `ws`.
   - `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` exits 0.
2. Rename that file to `crates/core/src/commands/ws/Bad.rs`. Then `cargo build --workspace --locked` exits non-zero, and
   the first line of the build script's error output starts with `crates/core/src/commands/ws/Bad.rs`.
3. Add `crates/core/topics/probe/x.md` with front matter `id: probe/x` and any one-line title, and a
   `` `winter-workspace context probe/x` `` span in `crates/core/topics/root.md`. Then `cargo build --workspace --locked`
   exits 0, and the generated `target/debug/build/winter-workspace-core-*/out/topics.rs` holds `probe/x` and its title.
   Change only that title and build again: the generated file holds the new title.
4. Restore the topic sources, then make the body of `crates/core/topics/safety.md` 16 lines. Then
   `cargo build --workspace --locked` exits non-zero, and the first line of the build script's error output starts with
   `crates/core/topics/safety.md`.

**Success.** Each run ends as stated, and `git status` of the scratch copy shows only the files that case added or changed, and nothing after cases 3 and 4 restore them.

Everything else about discovery is automatic: the path rules, the message of each, and the generated registry are unit
tests of the library, under `workspace:unit-test`.

### `workspace:manual-service-status`

Exercises `service status`, `service up` and its `start` alias, `service down`, and the hidden `service catalog`
through the built binary. Use it when changing the `service` group, any of these commands, their domain entries, the
provider set built into the binary, or their served guidance. No service, remote, or docker daemon is needed.
Docker, process-compose, and tmux are built in. Only docker is activated, and the steps that activate it run against a
recording stand-in for `docker` under `$tree/bin`, never the host's. No step creates a process-compose or tmux
configuration under its current name, since either would activate its provider and start that program from the `PATH`
of the run. The stand-in reaches the catalog of declared names, the starts, `--wait`, the status document, the provider's exit code and failure line,
and the stop. Exit 130 of `status` and of the wait, an interrupt of the start or stop calls, the not-made line, and
several providers at once are not reached through the binary: the unit tests of `services/commands.rs` hold them.
Complete the feature environment's provision step before building there.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. Run
from the checkout after bootstrap, in one Bash shell without `set -e`, since the expected failures need captured
statuses. Never substitute a live workspace for the fixture.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
base=$(realpath "${BLIZZARD_TMPDIR:-${TMPDIR:-/tmp}}") || exit 1
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-service-status.XXXXXX") || exit 1
ws=$tree/workspace; evidence=$tree/evidence
mkdir -p "$ws/.winter" "$evidence" "$tree/home" || exit 1
: >"$ws/.winter/config.toml"
run() { # run <name> <arguments>...: the exit, stdout, and stderr of one invocation, kept under evidence
  name=$1; shift
  (cd "$ws" && env -i "PATH=$tree/bin:/usr/bin:/bin" "HOME=$tree/home" OTEL_SDK_DISABLED=true "$binary" "$@") \
    >"$evidence/$name.out" 2>"$evidence/$name.err"
  code=$?
  printf '%s: %s -> exit %s, %s stdout bytes\n' "$name" "$*" "$code" "$(wc -c <"$evidence/$name.out")"
  cat "$evidence/$name.err"
}
mkdir -p "$tree/bin" "$tree/calls" "$tree/stub" || exit 1
cat >"$tree/bin/docker" <<'STUB'
#!/bin/sh
# A recording stand-in for docker. Each call leaves one file under calls/, named so that they sort in call order,
# holding its arguments and the variables a provider sets. Its answer is read from stub/<key>.out, .err, and .exit,
# where <key> is compose-ps-<project>, compose-<subcommand> for any other compose call, containers-<service> for a
# `ps` that filters on a service, ps for any other, logs-<container>, or restart.
tree=$(dirname "$(dirname "$0")")
key=$1
test "$key" = compose && key=compose-$6
test "$key" = compose-ps && key=compose-ps-$3
last=; service=
for word in "$@"; do
  last=$word
  case $word in label=com.docker.compose.service=*) service=${word#*=*=};; esac
done
case $key in
  ps) test -n "$service" && key=containers-$service;;
  logs) key=logs-$last;;
esac
call=$(mktemp "$tree/calls/$(date +%s%N).XXXXXX") || exit 97
{
  printf 'argv:'; printf ' %s' "$@"; echo
  env | grep -E '^(COMPOSE_PROJECT_NAME|WSD_[A-Z0-9_]*|WINTER_[A-Z_]*)=' | sort
} >"$call"
test -f "$tree/stub/$key.out" && cat "$tree/stub/$key.out"
test -f "$tree/stub/$key.err" && cat "$tree/stub/$key.err" >&2
test -f "$tree/stub/$key.exit" && exit "$(cat "$tree/stub/$key.exit")"
exit 0
STUB
chmod +x "$tree/bin/docker"
found=$(env -i "PATH=$tree/bin:/usr/bin:/bin" sh -c 'command -v docker')
test "$found" = "$tree/bin/docker" || { printf 'docker resolves to %s, not the stand-in\n' "$found" >&2; exit 1; }
calls() { # calls <name>: the calls recorded since the last one, printed in call order and kept under evidence
  mkdir "$evidence/$1.calls" || return
  for call in "$tree"/calls/*; do
    test -e "$call" || continue
    cat "$call"; mv "$call" "$evidence/$1.calls/"
  done
}
```

`run` puts `$tree/bin` first on the `PATH` of every invocation, and the block stops unless `docker` resolves there to
the stand-in: no step may reach the host's docker. `calls <name>` prints what the stand-in recorded since the last
`calls`, one `argv:` line and the recorded variables for each call.

Run the steps in order.

1. `run help --help` exits 0 listing `service`, and `run group-help service --help` exits 0 listing `down`, `start`,
   `status`, `stop`, and `up`. `run topic context service`, `run status-topic context service/status`, `run down-topic
   context service/down`, and `run up-topic context service/up` exit 0. `run bare service` exits 2 with the help of the
   group, and `run bogus service status --bogus`, `run bare-down service down`, `run bare-stop service stop`,
   `run bare-up service up`, `run bare-start service start`, `run bad-timeout service up alpha --timeout x`,
   `run neg-timeout service up alpha --timeout -1`, and `run backend-flag service up alpha --build` exit 2, the last
   naming `--build`. Neither help lists `catalog`.
2. With no provider configuration, `run none service status`, `run none-json service status --json`,
   `run none-pattern service status alpha/api`, `run none-down service down alpha`,
   `run none-stop service stop alpha`, `run none-up service up alpha`, `run none-start service start alpha`, and
   `run none-wait service up alpha --wait` each exit 1 with no stdout byte and one diagnostic that names the three
   `.winter/config/service-<backend>/config.toml` paths. `run none-catalog service catalog` exits 0 with no stderr
   byte and one line of JSON whose `services` is empty and whose `error` names the same three paths.
3. `mkdir -p "$ws/.winter/config/winter-service-tmux" && : >"$ws/.winter/config/winter-service-tmux/config.toml"`, then
   `run old service status`: exit 1, no stdout byte, and the diagnostic names both tmux paths and says to move the
   directory. `run old-catalog service catalog` and `run old-up service up alpha` end the same way. Then
   `rm -r "$ws/.winter/config/winter-service-tmux"`; `run current service status` exits 1 with the diagnostic of step 2,
   and `run current-catalog service catalog` prints the document of step 2. Moving the directory to its current name
   instead would activate the tmux provider, which starts `tmux` from the `PATH` of the run.
4. `printf '[capabilities]\n' >>"$ws/.winter/config.toml"`, then `run capabilities service status`: exit 1, no stdout
   byte, and the configuration error that names the replacement file.
5. Activate docker: a configuration that declares `db` in the workspace scope and `api` and `web` in the default one, an
   index for `alpha`, and what the stand-in answers `compose ps` with for each project.

   ```bash
   : >"$ws/.winter/config.toml"
   rm -rf "$ws/.winter/config/service-tmux"
   docker_config=$ws/.winter/config/service-docker
   mkdir -p "$docker_config" && : >"$docker_config/workspace.yml" && : >"$docker_config/env.yml"
   cat >"$docker_config/config.toml" <<'EOF'
   project_prefix = "scratch"
   environment_compose_file = "env.yml"
   workspace_compose_file = "workspace.yml"

   [[service]]
   name = "db"
   scope = "workspace"

   [[service]]
   name = "api"

   [[service]]
   name = "web"
   EOF
   printf '[env_index]\nalpha = 1\n' >"$ws/.winter/state.toml"
   cat >"$tree/stub/compose-ps-scratch-workspace.out" <<'EOF'
   {"Service":"db","Name":"scratch-workspace-db-1","ID":"c-db","State":"running","Health":"healthy"}
   EOF
   cat >"$tree/stub/compose-ps-scratch-alpha.out" <<'EOF'
   {"Service":"api","Name":"scratch-alpha-api-1","ID":"c-api","State":"running","Health":"healthy","Publishers":[{"PublishedPort":4020}]}
   {"Service":"web","Name":"scratch-alpha-web-1","ID":"c-web","State":"running"}
   EOF
   ```

   `run docker-catalog service catalog` exits 0 with no stderr byte and the one line
   `{"services":["workspace/db","*/api","*/web"]}`. `calls docker-catalog` prints nothing: the catalog reads the
   configuration alone.
6. `run docker-up service up alpha` exits 0 with no stdout byte; its stderr is the two lines that start
   `scratch-workspace: db ready` and `scratch-alpha: api, web ready`. `calls docker-up` prints six calls: for
   `scratch-workspace` with `$docker_config/workspace.yml`, then for `scratch-alpha` with `$docker_config/env.yml`, a
   `ps --all --no-trunc --filter label=com.docker.compose.project=<project>` project check, then `compose -p <project>
   -f <file> up -d`, then `compose -p <project> -f <file> ps --all --format json`. Each call of `scratch-alpha` records
   `COMPOSE_PROJECT_NAME=scratch-alpha`, `WINTER_PORT_BASE=4020`, `WSD_PORT_API=4020`, and `WSD_PORT_WEB=4021`; each of
   `scratch-workspace` records `COMPOSE_PROJECT_NAME=scratch-workspace` and no `WSD_PORT_` variable. `run docker-wait
   service up alpha --wait` exits 0 with the same streams, and `calls docker-wait` prints the same six calls, then the
   project check and the `compose … ps` of `scratch-alpha` once more, which is the wait.
7. `run docker-status service status --json alpha` exits 0 with no stderr byte and one document: `envs` holds the one
   entry of `alpha`, with `port_base` 4020, a null `session`, and the services `api`, `running` and `healthy` with
   `ports` `[4020]` and `handle` `scratch-alpha-api-1`, and `web`, `running` and `unknown` with no port and `handle`
   `scratch-alpha-web-1`. `calls docker-status` prints the project check and the `compose … ps` of `scratch-alpha`.
8. `echo 7 >"$tree/stub/compose-up.exit"; echo 'no such image' >"$tree/stub/compose-up.err"`, then `run docker-up-fails
   service up workspace`: exit 7, no stdout byte, and a stderr of `no such image`, then the one line `error: docker
   service provider — workspace: exit 7: docker exited with code 7`. `calls docker-up-fails` prints the project check
   and the `compose … up -d` of `scratch-workspace`, and no `compose … ps`. Then `rm "$tree"/stub/compose-up.*`.
9. `run docker-down service down alpha` exits 0 with no stdout and no stderr byte. `calls docker-down` prints the
   project check of `scratch-alpha`, then `compose -p scratch-alpha -f $docker_config/env.yml down`, whose `argv:` line
   ends with `down`: no `-v`, so every volume stays.
10. `sed -i '1i compose_file = "env.yml"' "$docker_config/config.toml"`, then `run legacy-status service status`: exit
    1, a stdout of `no services`, and two `error: docker service provider —` lines, for `alpha/*` and `workspace/*`,
    each naming `$docker_config/config.toml` and saying that `compose_file` is no longer read. `run legacy-catalog
    service catalog` exits 0 with the line `{"services":[]}` and one stderr line that starts `warning: docker service
    provider —` and says the same. `calls legacy` prints nothing: a refused configuration starts no docker.

**Success.** Each step's exit, streams, and recorded calls are as stated, and nothing outside `$tree` changed. Retain
the output of each `run` and `calls`, archive `evidence/` outside `$tree`, then remove only the exact fresh directory:
`case "$tree" in
"$base"/manual-service-status.*) rm -rf -- "$tree";; *) echo 'Refusing cleanup';; esac`.

### `workspace:manual-service-restart`

Exercises `service restart` through the built binary. Use it when changing the `service` group, `service restart`, its
domain entry, the routing of patterns, the provider set built into the binary, or its served guidance. No service or
remote is needed, and no docker daemon. Docker, process-compose, and tmux are built in. Only docker is activated, and
the steps that activate it run against a recording stand-in for `docker` under `$tree/bin`, never the host's. No step
creates a process-compose or tmux configuration under its current name, since either would activate its provider and
start that program from the `PATH` of the run. The stand-in reaches the containers call and the restart, a refused pattern, and the provider's exit
code and failure line. Routing among several providers and `aborted` after an interrupt are not reached through the
binary: the unit tests of `services/route.rs`, `services/restart.rs`, and the command file hold them. Complete the
feature environment's provision step before building there.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. Run
from the checkout after bootstrap, in one Bash shell without `set -e`, since the expected failures need captured
statuses. Never substitute a live workspace for the fixture.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
base=$(realpath "${BLIZZARD_TMPDIR:-${TMPDIR:-/tmp}}") || exit 1
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-service-restart.XXXXXX") || exit 1
ws=$tree/workspace; evidence=$tree/evidence
mkdir -p "$ws/.winter" "$evidence" "$tree/home" || exit 1
: >"$ws/.winter/config.toml"
run() { # run <name> <arguments>...: the exit, stdout, and stderr of one invocation, kept under evidence
  name=$1; shift
  (cd "$ws" && env -i "PATH=$tree/bin:/usr/bin:/bin" "HOME=$tree/home" OTEL_SDK_DISABLED=true "$binary" "$@") \
    >"$evidence/$name.out" 2>"$evidence/$name.err"
  code=$?
  printf '%s: %s -> exit %s, %s stdout bytes\n' "$name" "$*" "$code" "$(wc -c <"$evidence/$name.out")"
  cat "$evidence/$name.err"
}
mkdir -p "$tree/bin" "$tree/calls" "$tree/stub" || exit 1
cat >"$tree/bin/docker" <<'STUB'
#!/bin/sh
# A recording stand-in for docker. Each call leaves one file under calls/, named so that they sort in call order,
# holding its arguments and the variables a provider sets. Its answer is read from stub/<key>.out, .err, and .exit,
# where <key> is compose-ps-<project>, compose-<subcommand> for any other compose call, containers-<service> for a
# `ps` that filters on a service, ps for any other, logs-<container>, or restart.
tree=$(dirname "$(dirname "$0")")
key=$1
test "$key" = compose && key=compose-$6
test "$key" = compose-ps && key=compose-ps-$3
last=; service=
for word in "$@"; do
  last=$word
  case $word in label=com.docker.compose.service=*) service=${word#*=*=};; esac
done
case $key in
  ps) test -n "$service" && key=containers-$service;;
  logs) key=logs-$last;;
esac
call=$(mktemp "$tree/calls/$(date +%s%N).XXXXXX") || exit 97
{
  printf 'argv:'; printf ' %s' "$@"; echo
  env | grep -E '^(COMPOSE_PROJECT_NAME|WSD_[A-Z0-9_]*|WINTER_[A-Z_]*)=' | sort
} >"$call"
test -f "$tree/stub/$key.out" && cat "$tree/stub/$key.out"
test -f "$tree/stub/$key.err" && cat "$tree/stub/$key.err" >&2
test -f "$tree/stub/$key.exit" && exit "$(cat "$tree/stub/$key.exit")"
exit 0
STUB
chmod +x "$tree/bin/docker"
found=$(env -i "PATH=$tree/bin:/usr/bin:/bin" sh -c 'command -v docker')
test "$found" = "$tree/bin/docker" || { printf 'docker resolves to %s, not the stand-in\n' "$found" >&2; exit 1; }
calls() { # calls <name>: the calls recorded since the last one, printed in call order and kept under evidence
  mkdir "$evidence/$1.calls" || return
  for call in "$tree"/calls/*; do
    test -e "$call" || continue
    cat "$call"; mv "$call" "$evidence/$1.calls/"
  done
}
```

`run` puts `$tree/bin` first on the `PATH` of every invocation, and the block stops unless `docker` resolves there to
the stand-in: no step may reach the host's docker. `calls <name>` prints what the stand-in recorded since the last
`calls`, one `argv:` line and the recorded variables for each call.

Run the steps in order.

1. `run group-help service --help` exits 0, listing `restart`. `run topic context service/restart` exits 0. `run
   no-pattern service restart` exits 2 with no stdout byte.
2. With no provider configuration, `run none service restart alpha/api` exits 1 with no stdout byte and one diagnostic
   that names the three `.winter/config/service-<backend>/config.toml` paths.
3. `mkdir -p "$ws/.winter/config/winter-service-tmux" && : >"$ws/.winter/config/winter-service-tmux/config.toml"`, then
   `run old service restart alpha/api`: exit 1, no stdout byte, and the diagnostic names both tmux paths and says to
   move the directory.
4. `printf '[capabilities]\n' >>"$ws/.winter/config.toml"`, then `run capabilities service restart alpha/api`: exit 1,
   no stdout byte, and the configuration error that names the replacement file.
5. Activate docker: a configuration that declares `api` and `web`, an index for `alpha`, and the one container the
   stand-in answers the containers call of `api` with, labelled with the compose file of this workspace.

   ```bash
   : >"$ws/.winter/config.toml"
   rm -rf "$ws/.winter/config/winter-service-tmux"
   docker_config=$ws/.winter/config/service-docker
   mkdir -p "$docker_config" && : >"$docker_config/env.yml"
   printf 'project_prefix = "scratch"\nenvironment_compose_file = "env.yml"\n' >"$docker_config/config.toml"
   printf '\n[[service]]\nname = "%s"\n' api web >>"$docker_config/config.toml"
   printf '[env_index]\nalpha = 1\n' >"$ws/.winter/state.toml"
   printf 'c-api 1 "%s"\n' "$docker_config/env.yml" >"$tree/stub/containers-api.out"
   ```

   `run docker-restart service restart alpha/api` exits 0 with no stdout and no stderr byte. `calls docker-restart`
   prints two calls: the containers call, `ps --all --no-trunc` with the filters
   `label=com.docker.compose.project=scratch-alpha`, `label=com.docker.compose.service=api`, and
   `label=com.docker.compose.oneoff=False`, then `restart c-api`.
6. `run docker-glob service restart '*/api'` exits 1 with no stdout byte and the one line `error: docker service
   provider — */api: exit 1: the scope of a restart pattern is no glob: */api`. `calls docker-glob` prints nothing.
7. `echo 9 >"$tree/stub/restart.exit"; echo 'cannot restart' >"$tree/stub/restart.err"`, then `run docker-restart-fails
   service restart alpha/api`: exit 9, no stdout byte, and a stderr of `cannot restart`, then the one line `error:
   docker service provider — alpha/api: exit 9: a restart did not succeed`. `calls docker-restart-fails` prints the two
   calls of step 5.

**Success.** Each step's exit, streams, and recorded calls are as stated, and nothing outside `$tree` changed. Retain
the output of each `run` and `calls`, archive `evidence/` outside `$tree`, then remove only the exact fresh directory:
`case "$tree" in
"$base"/manual-service-restart.*) rm -rf -- "$tree";; *) echo 'Refusing cleanup';; esac`.

### `workspace:manual-service-logs`

Exercises `service logs` through the built binary. Use it when changing the `service` group, `service logs`, its domain
entry, the routing of patterns, the provider set built into the binary, or its served guidance. No service or remote is
needed, and no docker daemon. Docker, process-compose, and tmux are built in. Only docker is activated, and the steps
that activate it run against a recording stand-in for `docker` under `$tree/bin`, never the host's. No step creates a
process-compose or tmux configuration under its current name, since either would activate its provider and start that
program from the `PATH` of the run. The stand-in reaches the records and their render, the tail and `--timestamps`, a follow's fan-out
over two services, its closed-stdout stop, and its process cleanup. The time bounds, the failure lines, the provider's
exit code, exit 130 after an interrupt, and several providers at once are not reached through the binary: the unit tests
of `services/logs.rs` and the command file and the component test of `crates/core/tests/service_logs.rs` hold them.
Complete the feature environment's provision step before building there.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. Run
from the checkout after bootstrap, in one Bash shell without `set -e`, since the expected failures need captured
statuses. Never substitute a live workspace for the fixture.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
base=$(realpath "${BLIZZARD_TMPDIR:-${TMPDIR:-/tmp}}") || exit 1
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-service-logs.XXXXXX") || exit 1
ws=$tree/workspace; evidence=$tree/evidence
mkdir -p "$ws/.winter" "$evidence" "$tree/home" || exit 1
: >"$ws/.winter/config.toml"
run() { # run <name> <arguments>...: the exit, stdout, and stderr of one invocation, kept under evidence
  name=$1; shift
  (cd "$ws" && env -i "PATH=$tree/bin:/usr/bin:/bin" "HOME=$tree/home" OTEL_SDK_DISABLED=true "$binary" "$@") \
    >"$evidence/$name.out" 2>"$evidence/$name.err"
  code=$?
  printf '%s: %s -> exit %s, %s stdout bytes\n' "$name" "$*" "$code" "$(wc -c <"$evidence/$name.out")"
  cat "$evidence/$name.err"
}
mkdir -p "$tree/bin" "$tree/calls" "$tree/stub" || exit 1
cat >"$tree/bin/docker" <<'STUB'
#!/bin/sh
# A recording stand-in for docker. Each call leaves one file under calls/, named so that they sort in call order,
# holding its arguments and the variables a provider sets. Its answer is read from stub/<key>.out, .err, and .exit,
# where <key> is compose-ps-<project>, compose-<subcommand> for any other compose call, containers-<service> for a
# `ps` that filters on a service, ps for any other, logs-<container>, or restart.
tree=$(dirname "$(dirname "$0")")
key=$1
test "$key" = compose && key=compose-$6
test "$key" = compose-ps && key=compose-ps-$3
last=; service=
for word in "$@"; do
  last=$word
  case $word in label=com.docker.compose.service=*) service=${word#*=*=};; esac
done
case $key in
  ps) test -n "$service" && key=containers-$service;;
  logs) key=logs-$last;;
esac
call=$(mktemp "$tree/calls/$(date +%s%N).XXXXXX") || exit 97
{
  printf 'argv:'; printf ' %s' "$@"; echo
  env | grep -E '^(COMPOSE_PROJECT_NAME|WSD_[A-Z0-9_]*|WINTER_[A-Z_]*)=' | sort
} >"$call"
test -f "$tree/stub/$key.out" && cat "$tree/stub/$key.out"
test -f "$tree/stub/$key.err" && cat "$tree/stub/$key.err" >&2
case " $* " in *' --follow '*)
  # A held follow keeps the FIFO open for writing for as long as it runs, and prints a line every 0.2 seconds.
  if test -e "$tree/stub/hold"; then
    exec 9>"$tree/alive"
    while :; do echo held; sleep 0.2 9>&-; done
  fi;;
esac
test -f "$tree/stub/$key.exit" && exit "$(cat "$tree/stub/$key.exit")"
exit 0
STUB
chmod +x "$tree/bin/docker"
found=$(env -i "PATH=$tree/bin:/usr/bin:/bin" sh -c 'command -v docker')
test "$found" = "$tree/bin/docker" || { printf 'docker resolves to %s, not the stand-in\n' "$found" >&2; exit 1; }
calls() { # calls <name>: the calls recorded since the last one, printed in call order and kept under evidence
  mkdir "$evidence/$1.calls" || return
  for call in "$tree"/calls/*; do
    test -e "$call" || continue
    cat "$call"; mv "$call" "$evidence/$1.calls/"
  done
}
```

`run` puts `$tree/bin` first on the `PATH` of every invocation, and the block stops unless `docker` resolves there to
the stand-in: no step may reach the host's docker. `calls <name>` prints what the stand-in recorded since the last
`calls`, one `argv:` line and the recorded variables for each call.

Run the steps in order.

1. `run group-help service --help` exits 0, listing `logs`. `run topic context service/logs` exits 0. `run follow-help
   service logs --help` exits 0, listing `--follow`. `run no-pattern service logs`, `run tail-zero service logs --tail 0
   alpha/api`, `run tail-word service logs --tail x alpha/api`, and `run since-word service logs --since yesterday
   alpha/api` each exit 2 with no stdout byte.
2. With no provider configuration, `run none service logs alpha/api` and `run none-follow service logs --follow
   alpha/api` each exit 1 with no stdout byte and one diagnostic that names the three
   `.winter/config/service-<backend>/config.toml` paths.
3. `mkdir -p "$ws/.winter/config/winter-service-tmux" && : >"$ws/.winter/config/winter-service-tmux/config.toml"`, then
   `run old service logs alpha/api` and `run old-follow service logs --follow alpha/api`: each exits 1 with no stdout
   byte, and the diagnostic names both tmux paths and says to move the directory.
4. `printf '[capabilities]\n' >>"$ws/.winter/config.toml"`, then `run capabilities service logs alpha/api` and `run
   capabilities-follow service logs --follow alpha/api`: each exits 1 with no stdout byte and the configuration error
   that names the replacement file.
5. Activate docker: a configuration that declares `api` and `web`, an index for `alpha`, one container of each, labelled
   with the compose file of this workspace, and the lines the stand-in answers `logs` of each with.

   ```bash
   : >"$ws/.winter/config.toml"
   rm -rf "$ws/.winter/config/winter-service-tmux"
   docker_config=$ws/.winter/config/service-docker
   mkdir -p "$docker_config" && : >"$docker_config/env.yml"
   printf 'project_prefix = "scratch"\nenvironment_compose_file = "env.yml"\n' >"$docker_config/config.toml"
   printf '\n[[service]]\nname = "%s"\n' api web >>"$docker_config/config.toml"
   printf '[env_index]\nalpha = 1\n' >"$ws/.winter/state.toml"
   for service in api web; do
     printf 'c-%s 1 "%s"\n' "$service" "$docker_config/env.yml" >"$tree/stub/containers-$service.out"
   done
   printf '2026-01-01T00:00:01Z api one\n2026-01-01T00:00:03Z api two\n' >"$tree/stub/logs-c-api.out"
   printf '2026-01-01T00:00:02Z web one\n' >"$tree/stub/logs-c-web.out"
   ```

   `run docker-backlog service logs --tail 5 --timestamps alpha` exits 0 with no stderr byte and the three lines
   `2026-01-01T00:00:01Z alpha/api | api one`, `2026-01-01T00:00:03Z alpha/api | api two`, and `2026-01-01T00:00:02Z
   alpha/web | web one`. `calls docker-backlog` prints four calls: the containers call of `api` and then of `web`, each
   a `ps --all --no-trunc` with the filters `label=com.docker.compose.project=scratch-alpha`,
   `label=com.docker.compose.service=<service>`, and `label=com.docker.compose.oneoff=False`, then `logs --timestamps
   --tail 5 c-api` and `logs --timestamps --tail 5 c-web`.
6. `run docker-follow service logs --follow alpha`: each stand-in prints its lines and exits, so the follow ends by
   itself with exit 0 and no stderr byte. Its stdout holds `alpha/api | api one` before `alpha/api | api two`, and
   `alpha/web | web one` at any place among them. `calls docker-follow` prints the two containers calls, then `logs
   --timestamps --tail 200 --follow c-api` and `logs --timestamps --tail 200 --follow c-web` in either order.
7. A follow whose stdout closes. Each stand-in now holds the FIFO `$tree/alive` open and prints a line every 0.2 seconds
   until it is ended; the reader of the FIFO meets its end only once no stand-in is left.

   ```bash
   mkfifo "$tree/alive" && : >"$tree/stub/hold"
   cat "$tree/alive" >/dev/null &
   reader=$!
   (cd "$ws" && env -i "PATH=$tree/bin:/usr/bin:/bin" "HOME=$tree/home" OTEL_SDK_DISABLED=true \
      "$binary" service logs --follow alpha 2>"$evidence/docker-closed.err"
    echo "$?" >"$evidence/docker-closed.exit") | head -n 1 >"$evidence/docker-closed.out"
   for _ in $(seq 50); do kill -0 "$reader" 2>/dev/null || break; sleep 0.1; done
   if kill -0 "$reader" 2>/dev/null; then
     echo 'a stand-in still holds the FIFO' >&2; kill "$reader"
   else
     echo released >"$evidence/docker-closed.released"
   fi
   rm "$tree/stub/hold"
   ```

   Expect `docker-closed.exit` to hold `1`, `docker-closed.out` one line, `docker-closed.err` no byte, and
   `docker-closed.released` the line `released`: the follow ended once `head` closed its stdout, and it left no stand-in
   running. `calls docker-closed` prints the calls of step 6.

**Success.** Each step's exit, streams, and recorded calls are as stated, and nothing outside `$tree` changed. Retain
the output of each `run` and `calls`, archive `evidence/` outside `$tree`, then remove only the exact fresh directory:
`case "$tree" in
"$base"/manual-service-logs.*) rm -rf -- "$tree";; *) echo 'Refusing cleanup';; esac`.

### `workspace:manual-service-tmux-log-writer`

Exercises the hidden `service tmux-log-writer` through the built binary. Use it when changing that command or the
capture writer, `log_writer.rs`, or the log-file port. No service or remote is needed. It shows what no automated tier
does: lines echoed as a slow producer sends them through real pipes, what SIGINT and SIGTERM do to the running writer,
and an echo into a closed pipe. Complete the feature environment's provision step before building there.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. Run
from the checkout after bootstrap, in one Bash shell on Linux without `set -e`, since the expected failures need
captured statuses. Never substitute a live workspace for the fixture.

```bash
cargo build --workspace --locked || exit 1
B=$(realpath target/debug/winter-workspace)
root=$(realpath "${BLIZZARD_TMPDIR:-${TMPDIR:-/tmp}}") || exit 1
p=$root
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
base=$(mktemp -d "$root/manual-service-tmux-log-writer.XXXXXX") || exit 1
mkdir -p "$base/workspace/.winter" && : >"$base/workspace/.winter/config.toml" || exit 1
cd "$base/workspace" || exit 1
export OTEL_SDK_DISABLED=true
```

Run the cases in order. `<time>` stands for a UTC time such as `2026-01-02T03:04:05.000006Z`, followed by one tab.

| Case                        | Run                                                                                                                                      | Expected                                                                                                                                                                                      |
| --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1. Live echo                | `(for i in 1 2 3; do echo "line $i"; sleep 1; done) \| "$B" service tmux-log-writer logs/api.log`                                        | Each line appears about 1 s after the one before, not all at the end. Exit 0. `logs/` was made, and `logs/api.log` holds `<time>line 1` to `<time>line 3`.                                    |
| 2. New segment per launch   | `echo again \| "$B" service tmux-log-writer logs/api.log`                                                                                | Exit 0. `logs/api.log.1` holds case 1's three entries; `logs/api.log` holds one `again` entry.                                                                                                |
| 3. Rotation bound           | `seq 1 50 \| "$B" service tmux-log-writer logs/rot.log --rotate-size 200 --max-rotations 2`                                              | Exit 0. Of `rot.log*`, only `rot.log`, `rot.log.1`, and `rot.log.2` exist, each at most 200 bytes; `cat logs/rot.log.2 logs/rot.log.1 logs/rot.log` gives consecutive numbers ending at `50`. |
| 4. Rotation off             | `printf 'a\nb\n' \| "$B" service tmux-log-writer logs/keep.log --rotate-size 10 --max-rotations 0`, twice                                | Each exits 0. One `keep.log` with four entries and no `keep.log.*`.                                                                                                                           |
| 5. SIGINT                   | `set -m; (echo a; echo b; exec sleep 30) \| "$B" service tmux-log-writer logs/int.log 2>notice & set +m`, then the steps below the table | Exit 1; `notice` holds `aborted`; both entries are in `logs/int.log`.                                                                                                                         |
| 6. SIGTERM                  | As case 5 with `logs/term.log` and `kill -TERM`                                                                                          | Exit 143; `notice` is empty; both entries are in `logs/term.log`.                                                                                                                             |
| 7. Echo into a closed pipe  | `{ sleep 1; echo a; } \| "$B" service tmux-log-writer logs/pipe.log \| true`, then `echo "${PIPESTATUS[1]}"`                             | `1`. `logs/pipe.log` exists and is empty: the echo comes before the write.                                                                                                                    |
| 8. Usage and help           | `"$B" service tmux-log-writer`, then `"$B" service --help`                                                                               | The first exits 2. The second exits 0 and does not list `tmux-log-writer`.                                                                                                                    |

In cases 5 and 6, wait until the log holds two lines, send the signal to the writer's process id, `$!`, alone, and read
the exit code from `wait $!`. `wait` returns only once the producer's `sleep` has ended too, since it waits for the job,
so the producer needs no cleanup.

**Success.** Every case ends as stated, and nothing outside `$base` changed. Retain each case's command, exit code,
`ls logs/`, and file contents outside `$base`, then remove only the exact fresh directory: `cd "$root"`, then
`case "$base" in "$root"/manual-service-tmux-log-writer.*) rm -rf -- "$base";; *) echo 'Refusing cleanup';; esac`.

### `workspace:manual-tmux`

Exercises the tmux provider against a real tmux server through the built binary, and checks that `context
setup/service-orchestration` says what the run showed. Use it when changing the provider, `log_writer.rs`, or the tmux
topic text. No automated tier starts a real tmux, so it alone shows the session and its marks, the capture writer in a
pane, the follow of both log modes, restart rotation, and the refusal of a session with no mark. Complete the feature
environment's provision step before building there. It needs tmux and Linux, and `~/.tmux.conf` must set neither
`base-index` nor `pane-base-index`, since the server loads it and the targets `0.0` and `0.1` depend on it.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. Run
from the checkout after bootstrap, in one Bash shell without `set -e`, since the expected failures need captured
statuses. The host may run a live `winter` tmux server and a `winter` binary of its own: the fixture never reaches
either. `TMUX_TMPDIR` is set inside `$base` and `TMUX` is unset in every shell of the run, so the server is the run's
own. Both services are of the `workspace` scope with no `[service.env]`, so no launch line runs `winter env`. The layout
hook splits window 0 and refuses a socket outside `$base`. Each `cmd` runs its loop in a child process, `sh -c`, since a
loop of builtins in the pane's shell reads `stopped` between its `sleep`s. Never substitute a live workspace for the
fixture.

```bash
cargo build --workspace --locked || exit 1
B=$(realpath target/debug/winter-workspace)
root=$(realpath "${BLIZZARD_TMPDIR:-${TMPDIR:-/tmp}}") || exit 1
p=$root
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
base=$(mktemp -d "$root/manual-tmux.XXXXXX") || exit 1
ws=$base/workspace
mkdir -p "$ws/.winter/config/service-tmux" "$base/tmux" || exit 1
printf 'service_prefix = "mt%s"\n' "$$" >"$ws/.winter/config.toml"
export TMUX_TMPDIR=$base/tmux OTEL_SDK_DISABLED=true
unset TMUX
cat >"$ws/.winter/config/service-tmux/layout.sh" <<HOOK
#!/bin/sh
case "\${TMUX%%,*}" in "$base"/*) ;; *) echo 'foreign tmux socket' >&2; exit 1;; esac
exec tmux -L "\$WINTER_TMUX_SOCKET" split-window -d -t "\$WINTER_TMUX_SESSION:0"
HOOK
chmod +x "$ws/.winter/config/service-tmux/layout.sh"
cat >"$ws/.winter/config/service-tmux/config.toml" <<'TOML'
workspace_layout_hook = "layout.sh"
[logs]
rotate_size_bytes = 1048576

[[service]]
name = "filer"
scope = "workspace"
target = "0.0"
cmd = "sh -c 'i=0; while :; do i=$((i+1)); echo file-$i; sleep 1; done'"

[[service]]
name = "paner"
scope = "workspace"
target = "0.1"
log = "pane"
cmd = "sh -c 'i=0; while :; do i=$((i+1)); echo pane-$i; sleep 1; done'"
TOML
cd "$ws" || exit 1
S=mt$$-workspace
```

Run the cases in order, with `sleep 2` after each start so the services are running. `<time>` stands for a UTC time such
as `2026-01-02T03:04:05.000006Z`, followed by one tab.

| Case                          | Run                                                                                                                                                                                                  | Expected                                                                                                                                                                                                                                                                                                                                                             |
| ----------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1. Up                         | `"$B" service up workspace`, then `tmux -L winter has-session -t "=$S:"`, `tmux -L winter show-options -v -t "=$S:" @winter-workspace` and `@winter-scope`, `tmux -L winter list-panes -s -t "=$S:" -F '#{window_index}.#{pane_index}'`, and `"$B" service status workspace` | `up` exits 0 with stderr `started in session <prefix>-workspace`. `has-session` exits 0, which shows that the attach target `tmux -L winter attach -t '=<session>:'` resolves; the run is headless, so do not attach. The marks are the path of `workspace/` and `workspace`. The panes are `0.0` and `0.1`. Status shows `filer` and `paner` `running`. |
| 2. Follow                     | `set -m; "$B" service logs --follow workspace >"$base/follow.out" 2>"$base/follow.err" & fp=$!; set +m`, then `sleep 4; kill -INT $fp; wait $fp`, then `"$B" service status workspace`, run within a few seconds of case 1 | The exit is 130. `follow.out` interleaves lines of `workspace/filer` and `workspace/paner`. `follow.err` holds only the two pane-mode warnings. Both services are still `running`. The pane has room only for a pane's height of lines: a follow of the pane-mode service emits nothing more once it is full, so do not run this case later.                              |
| 3. Log and restart rotation   | `head -2 .winter/logs/filer.log`, then `"$B" service restart workspace/filer`, then `sleep 3; ls .winter/logs; head -2 .winter/logs/filer.log.1; wc -l .winter/logs/*`                              | Before: entries `<time>file-1` and `<time>file-2`. The restart exits 0 with `restarted filer in <session>:0.0`. Afterwards `filer.log.1` holds the old entries from `file-1`, and `filer.log` is new and growing.                                                                                                                                                    |
| 4. Partial down               | `"$B" service down workspace/filer`, then `"$B" service status workspace`, then `tmux -L winter list-panes -s -t "=$S:" -F '#{pane_index} #{pane_pid}'`                                              | Exit 0 with stderr `stopped filer in <session>; session still running`. `filer` is `stopped` and `paner` is `running`. Both panes and their shells remain.                                                                                                                                                                                                           |
| 5. Whole down                 | `"$B" service down workspace`, then `tmux -L winter has-session -t "=$S:"`                                                                                                                          | `down` exits 0. `has-session` exits 1: the session is gone.                                                                                                                                                                                                                                                                                                           |
| 6. Session with no mark       | `tmux -L winter new-session -d -s "$S"`, then `"$B" service up workspace`, then `"$B" service down workspace`, each with stdout to a file, then `tmux -L winter has-session -t "=$S:"`, then `tmux -L winter kill-session -t "=$S:"` | Both calls exit 1 with empty stdout, and each stderr says the session carries no workspace mark. `has-session` exits 0: nothing was stopped. The `kill-session` is the by-hand removal the message gives.                                                                                                                                                            |
| 7. The topic                  | `"$B" context setup/service-orchestration`                                                                                                                                                          | The `## tmux` section agrees with cases 1 to 6: the session name `<prefix>-<scope>`, the two marks, the attach target, the segment names `<name>.log` and `<name>.log.1`, the rotation by a restart, and the limit of following a pane-mode service. It claims nothing the run contradicted.                                                                           |

**Success.** Every case ends as stated. `tmux -L winter kill-server`, run in the same shell, ends the run's server; "no
server running" or "server exited unexpectedly" is acceptable, since the server exits with its last session. No process
of the run remains: `pgrep -af "$base"` finds none. Nothing outside `$base` changed, and the host's own `winter` tmux
server was not reached. Retain each case's command, exit code, and key output outside `$base`, then remove only the exact
fresh directory: `cd "$root"`, then
`case "$base" in "$root"/manual-tmux.*) rm -rf -- "$base";; *) echo 'Refusing cleanup';; esac`.

### `workspace:manual-process-compose`

Exercises the process-compose provider against a real process-compose daemon through the built binary, and checks that
`context setup/service-orchestration` says what the run showed. Use it when changing the provider or the process-compose
topic text. No automated tier starts a real process-compose, so it alone shows the dependency order, a repeated `up`
updating a running daemon, the log truncation a restart makes and the follow over it, the recovery of a killed daemon,
the refusal of a live one that does not answer, the unbounded wait on a stopped one, and the fallback socket. It does
not show a `url` probe, a restart policy or startup retries, a failing probe and its threshold, or the restart a changed
`--timeout` or substituted value makes; those claims of the topic rest on the code and the supervisor's documentation.
Complete the feature environment's provision step before building there. It needs Linux and exactly process-compose
1.122.0 on the host's `PATH`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. Run
from the checkout after bootstrap, in one Bash shell without `set -e`, since the expected failures need captured
statuses. The host may run process-compose daemons and a `winter` binary of its own: the fixture never reaches either.
Every invocation runs through `run`, whose `PATH` is `$tree/bin` and the base system only: `$tree/bin` holds a link to
the host's process-compose, so no other program of its directory is found, and a stand-in `winter` that answers
`env <scope> --resolve` with one fixed `export` and never starts the built binary. `TMPDIR` is `$tree/tmp`, where every
process-compose client writes its own log, and `XDG_RUNTIME_DIR` is `$tree/run`, so a fallback socket can only be made
inside the tree. The tree is named short, since the fallback socket path must fit 107 bytes. The scopes are `workspace`,
the feature environment `alpha`, and one whose name is just long enough that its primary socket path does not fit; which
path a scope takes depends on the length of the temporary root, so the cases read the socket from `state.json`. Each
service runs `$tree/bin/svc <name>`, which prints `<name>-<n>` once a second and leaves a `$tree/bin/linger` child, a
grandchild of the daemon, so a killed daemon leaves something of its session to reap, and every process of the run but
a `sleep` has `$tree` on its command line. Never substitute a live workspace for the fixture.

```bash
cargo build --workspace --locked || exit 1
B=$(realpath target/debug/winter-workspace)
pc=$(command -v process-compose) || { echo 'process-compose is not on PATH' >&2; exit 1; }
root=$(realpath "${BLIZZARD_TMPDIR:-${TMPDIR:-/tmp}}") || exit 1
p=$root
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$root/mpc.XXXXXX") || exit 1
ws=$tree/workspace; evidence=$root/mpc-evidence.${tree##*.}
mkdir -p "$ws/.winter/config/service-process-compose" "$ws/alpha" "$tree/bin" "$tree/home" "$tree/run" "$tree/tmp" \
  "$evidence" || exit 1
printf 'service_prefix = "mpc"\n' >"$ws/.winter/config.toml"
ln -s "$(realpath "$pc")" "$tree/bin/process-compose"
cat >"$tree/bin/winter" <<'STAND'
#!/bin/sh
test "$1" = env && test "$3" = --resolve || { echo "stand-in winter: unexpected $*" >&2; exit 2; }
printf 'export MPC_SCOPE=%s\n' "$2"
STAND
cat >"$tree/bin/svc" <<SVC
#!/bin/sh
"$tree/bin/linger" &
i=0; while :; do i=\$((i+1)); echo "\$1-\$i"; sleep 1; done
SVC
printf '#!/bin/sh\nwhile :; do sleep 5; done\n' >"$tree/bin/linger"
chmod +x "$tree/bin/winter" "$tree/bin/svc" "$tree/bin/linger"
long=l; while test $(( ${#ws} + 1 + ${#long} + 32 )) -le 107; do long=${long}l; done
mkdir "$ws/$long" || exit 1
printf '[env_index]\nalpha = 1\n%s = 2\n' "$long" >"$ws/.winter/state.toml"
fallback=$tree/run/winter-pc-$(id -u)/0123456789abcdef.sock
test ${#fallback} -le 107 || { printf 'Fallback socket of %s bytes; use a shorter root\n' ${#fallback} >&2; exit 1; }
for scope in "$ws" "$ws/alpha" "$ws/$long"; do
  primary=$scope/.winter/process-compose/pc.sock
  if test ${#primary} -le 107; then kind=primary; else kind=fallback; fi
  printf '%s: %s, primary %s bytes\n' "$scope" "$kind" ${#primary}
done | tee "$evidence/sockets.txt"
pcenv() { env -i "PATH=$tree/bin:/usr/bin:/bin" "HOME=$tree/home" "TMPDIR=$tree/tmp" OTEL_SDK_DISABLED=true \
  "XDG_RUNTIME_DIR=$tree/run" "$@"; }
run() { # run <name> <arguments>...: the exit, stdout, and stderr of one invocation, kept under evidence
  name=$1; shift
  (cd "$ws" && pcenv "$B" "$@") >"$evidence/$name.out" 2>"$evidence/$name.err"
  code=$?
  printf '%s: %s -> exit %s\n' "$name" "$*" "$code"
  cat "$evidence/$name.out" "$evidence/$name.err"
}
found=$(pcenv sh -c 'command -v winter')
test "$found" = "$tree/bin/winter" || { printf 'winter resolves to %s, not the stand-in\n' "$found" >&2; exit 1; }
pcenv process-compose version 2>/dev/null | grep -q '^Version: *v1\.122\.0$' ||
  { echo 'process-compose is not 1.122.0' >&2; exit 1; }
cat >"$ws/.winter/config/service-process-compose/config.toml" <<TOML
[[service]]
name = "cache"
scope = "workspace"
cmd = "$tree/bin/svc cache"

[[service]]
name = "db"
cmd = "$tree/bin/svc db"
health = { type = "cmd", target = "true" }

[[service]]
name = "api"
cmd = "$tree/bin/svc api"
depends_on = ["db"]
health = { type = "cmd", target = "true" }

[[service]]
name = "worker"
cmd = "$tree/bin/svc worker"
TOML
st=$ws/alpha/.winter/process-compose
sid() { sed 's/.*"sid":\([0-9]*\).*/\1/' "$st/state.json"; }
sock() { sed 's/.*"socket":"\([^"]*\)".*/\1/' "$st/state.json"; }
```

`sockets.txt` names the scopes that take the primary socket and those that take the fallback. process-compose prints a
notice of a newer version on stderr, which `run` shows; it is not a failure. `ps -o pid,args -s "$(sid)"` lists the
processes of `alpha`'s daemon session, and `sock` prints its socket. Run the cases in order, with `sleep 2` after each
start.

1. **Up.** `run up service up alpha --wait`, then `run status service status --json`. `up` exits 0. The document shows
   `workspace/cache`, and `alpha`'s `db`, `api`, and `worker`, `running`, with `db` and `api` `healthy`, and the `since`
   of `api` after that of `db`. `$long`'s services are `stopped`.
   `tr '\0' '\n' </proc/$(pgrep -f "$tree/bin/svc api$")/environ` holds `MPC_SCOPE=alpha`: the launch line ran the
   stand-in.
2. **Repeated up.** `pgrep -af "$tree/bin/svc"`, `run up-again service up alpha`, and `pgrep -af "$tree/bin/svc"` again:
   every pid is kept. Then change `api`'s `cmd` to `$tree/bin/svc api-v2` in `config.toml` and
   `run up-changed service up alpha`: `api-v2` has a new pid, and `db`, `worker`, and `cache` keep theirs. The first
   line of `$st/logs/api.log` holds `api-v2-1`.
3. **Undeclared.** Remove the `worker` table from `config.toml`, then `run up-removed service up alpha` and
   `run status-removed service status --json alpha`: no `worker` in the document, and none in
   `pgrep -af "$tree/bin/svc"`.
4. **Partial down.** `run down-api service down alpha/api`, then `ps -o pid,args -s "$(sid)"`: the daemon and `db`
   remain, and no `api`. Then `run up-api service up alpha` starts `api` again.
5. **Follow and restart.** `set -m; run follow service logs --follow --tail all workspace alpha & fp=$!; set +m`, then
   `sleep 4; n=$(wc -l <"$st/logs/db.log"); last=$(tail -1 "$st/logs/db.log")`, then
   `run restart-db service restart alpha/db; sleep 1; wc -l <"$st/logs/db.log"; grep -cF -- "$last" "$st/logs/db.log"`,
   then `sleep 4; kill -INT -- -$fp; wait $fp`. The restart exits 0. The log holds fewer lines than `n` and no copy of
   `$last`, and its first line holds `db-1`: the restart truncated it. `run` prints the follow's exit, 130, with an
   empty `follow.err`. `follow.out` holds lines of `workspace/cache`, `alpha/db`, and `alpha/api`; the `alpha/db` lines
   count up from `db-1`, then start again at `db-1` after the restart, and no line of the run before the restart
   appears twice. `pgrep -af "$tree/bin/svc"` shows every service still running.
6. **Killed daemon.** `s=$(sid); k=$(sock); kill -KILL $s; sleep 1; ps -o pid,args -s $s`: only `linger` processes and
   their `sleep` children are left. `run down-killed service down alpha` exits 0 with one warning that it ended the
   leftover processes of the daemon at `$k`; `ps -o pid,args -s $s` lists nothing; neither `$k` nor `$st/state.json`
   exists.
7. **Daemon that does not answer.** `run up-live service up alpha; s=$(sid); k=$(sock); rm "$k"; : >"$k"`, then
   `run up-refused service up alpha` and `run down-refused service down alpha`: each exits 1 naming session `$s` and
   `$k`, and `ps -o pid,args -s $s` still lists the daemon and every service. Then `kill -TERM $s; sleep 2` and
   `run down-ended service down alpha`: exit 0, the session is empty, and neither `$k` nor `$st/state.json` exists.
8. **Stopped daemon.** `run up-stop service up alpha; s=$(sid); k=$(sock); kill -STOP $s; t0=$(date +%s)`, then
   `run up-stopped service up alpha --timeout 5 & up=$!; sleep 30`, then `pgrep -af 'process list' | grep -F -- "$k"`
   and `ps -o pid,stat,args -s $s`: 30 seconds on, six times the `--timeout`, the `up` still runs, one
   `process-compose … process list` client of `$k` waits, and the session's processes are all there with the daemon in
   state `T`: nothing was signalled. Then `kill -CONT $s; wait $up; echo $(( $(date +%s) - t0 ))`: the `up` exits 0
   within a few seconds of the SIGCONT. Record how long it waited.
9. **Long scope root.** `run up-long service up $long`, then `cat $ws/$long/.winter/process-compose/state.json` and
   `stat -c %a "$tree/run/winter-pc-$(id -u)"`: exit 0, the `socket` is `$tree/run/winter-pc-<uid>/<16 hex>.sock`, and
   the directory's mode is `700`.
10. **The topic.** `run topic context setup/service-orchestration`: the `## process-compose` section agrees with cases 1
    to 9: the dependency order, the update of a repeated `up`, the truncation by a restart and the follow over it, the
    recovery of a killed daemon, the refusal of a live one that does not answer, the unbounded wait on a stopped one,
    and the fallback socket. It claims nothing the run contradicted. The claims this method does not show, named above,
    are not judged here.

**Success.** Every case ends as stated. `run final-alpha service down alpha`, `run final-long service down $long`, and
`run final-workspace service down workspace` each exit 0, after which `pgrep -af "$tree"` finds nothing and
`$tree/run/winter-pc-<uid>/` is empty. Nothing outside `$tree` and `$evidence` changed: every process-compose client log
is under `$tree/tmp`, and no host daemon was reached. When a run ends early, end its processes first, all of them
started from `$tree`: `pkill -CONT -f -- "$tree"`, then `pkill -KILL -f -- "$tree"`, then `pgrep -af "$tree"` finds
nothing. The evidence under `$evidence` is retained outside the tree; remove only the exact fresh directory:
`cd "$root"`, then `case "$tree" in "$root"/mpc.*) rm -rf -- "$tree";; *) echo 'Refusing cleanup';; esac`.

### `workspace:manual-interrupt`

Exercises what the built binary does with SIGINT: that `main` calls the installer of `crates/cli/src/interrupt.rs`, and
what an interrupt then does to the process. Use it when a change touches that file, the start of `main`, or hook
execution.

Nothing automatic shows this. The unit tests of `interrupt.rs` prove the installer and the handler in a test process
that raises the signal on itself, and no test sends SIGINT to the binary, by the rule on signals of
[testing.md](../standards/testing.md#what-a-test-never-does). What SIGINT does to a running capture writer is a case of
`workspace:manual-service-tmux-log-writer`.

**Setup.** Make a scratch copy of the checkout under a temporary directory, where no directory at or above the copy
holds a `.winter/config.toml`, as the built-binary rule of [AGENTS.md](../../AGENTS.md#standing-rules) has it, and work
only there, in bash on Linux. Run `cargo build --workspace --locked`. Then make a pipe and fill it, so that the binary
waits in its first write of the help text until it is signalled or the pipe is read:

```sh
mkfifo full
exec 3<>full
head -c 65536 /dev/zero >&3
```

Run the two cases in order. In each, start the binary as the table says and keep the process id `$!`. Send `kill -INT`
to that id alone, and only once the process is waiting in its write, which `State: S (sleeping)` in `/proc/<id>/status`
shows: a signal that lands before `main` has called the installer meets the default disposition and ends the process by
the signal, with no notice. Read the exit code from `wait` on the id.

| Started                                                                               | Then                                                            | Expected                                                                |
| ------------------------------------------------------------------------------------- | --------------------------------------------------------------- | ----------------------------------------------------------------------- |
| `set -m`, then `target/debug/winter-workspace --help >full 2>notice 3>&- &`, `set +m` | `kill -INT`                                                     | Exit 1; `notice` holds `aborted` and a newline, once.                   |
| `trap '' INT`, then `target/debug/winter-workspace --help >full 2>notice 3>&- &`      | `kill -INT`; then read the pipe: `head -c 65536 <&3 >/dev/null` | The process is still there after the signal. Exit 0; `notice` is empty. |

A script starts a background command with SIGINT ignored unless job control is on, which is why the first case turns it
on. A binary left waiting ends when the shell that holds descriptor 3 ends, since its write then fails.

**Hook process group.** Use the isolated setup and `fixture` of
[`workspace:manual-ws-init`](#workspacemanual-ws-init) in a separate shell. In a fresh `fixture hook-interrupt`,
declare a local standalone `sleeper` with `on_env_init = "hook"` and make it a git repository as in that method's
**Workspace hooks** case. Write its executable hook, with `$tree` expanded when the script is written:

```bash
cat >"$ws/sleeper/hook" <<SH
#!/bin/sh
trap 'echo received >"$tree/hook-signalled"; exit 130' INT
echo hook-ready
sleep 300
SH
chmod +x "$ws/sleeper/hook"
```

Use the **Interrupt/restart** supervisor of `workspace:manual-ws-init`, including its reserved session leader,
ownership check, bounded waits, release, and failure cleanup. In its scratch supervisor script, start
`"$binary" ws init alpha --json` instead of bare `ws init --json`; in both readiness checks replace
`interrupt-ready` with `hook-ready`. Before the ownership-checked SIGINT, also wait, with the same readiness deadline,
for `ps -eo pgid=,args=` to show `sleep 300` in the reserved group. Require both that observation and the readiness
event again before signalling. The trap is installed before the event, and observing the foreground sleep ensures the
signal reaches it as well as the hook. Do not signal on a timeout; use the supervisor's ownership-checked failure
cleanup. The binary exits 1 with `aborted` on stderr without waiting for 300 seconds, and `$tree/hook-signalled`
contains `received`. Verify the signal file and the absence of other session members before releasing the leader.

**Success.** Each case ends as stated, and `git status` of the scratch copy shows only `notice`: git does not list a
pipe. The hook case leaves no process in its reserved group.

### `workspace:manual-doctor`

Exercises `doctor` through the built binary. Use it when changing the doctor command's wiring, its human report, or its
events. Component and executable tests cover the same contract automatically.

**Setup.** Build with `cargo build --workspace --locked`, then set `binary` to the absolute path of the resulting
`target/debug/winter-workspace`. Create a fresh temporary directory outside any real workspace; verify that no ancestor
holds `.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run.
Keep evidence in a sibling `evidence/` directory. Set `OTEL_SDK_DISABLED=true` for every invocation.

1. **Failing manifest.** `workspace/` declares one `[[standalone_repository]]` whose directory is a `git init`ed
   checkout holding `winter-ext.toml` = `hooks = 1`. Save a `find` listing. Run `"$binary" doctor --json`: exit 1;
   stdout is `started`, the `core` rows `git binary` `pass`, `.winter/config.toml` `pass` `parses`, and
   `standalone repo: <extension>` `pass`, the extension's `manifest` `fail`, the `services` `providers` `warn`, then
   `finished` with `total 5, fails 1, warns 1`; stderr empty. Run `"$binary" doctor`: exit 1; stdout holds `[<extension>]` and
   `[services]` groups and no footer; stderr ends `✗ 1 fail / 1 warn / 5 total`.
2. **Terminal styling.** Run human `doctor` with stdout on a PTY, as `workspace:manual-agents` obtains one: each glyph
   alone carries SGR 31 or 33. With stdout a pipe, no SGR byte appears.
3. **Healthy.** Replace the manifest with a valid empty one. `doctor` exits 0 and stdout ends with an empty line and
   `! 1 warn / 4 total`; `doctor --json` exits 0 with `finished` `fails 0`.
4. **No workspace, bad configuration.** From a directory with no workspace above it, and in a workspace whose
   `.winter/config.toml` does not parse, each form exits 1 with zero stdout bytes and the configuration error naming
   the file and cause on stderr.
5. **Hidden.** `"$binary" --help` does not list `doctor`; `"$binary" doctor --help` exits 0.
6. **Core.** Declare `api` and `web` as `[[project_repository]]`; `git init` and commit each under `projects/`. Run
   `git worktree add -b alpha alpha/<p>` for both and write `.winter/state.toml` as `[env_index]` / `alpha = 2`. Save a
   `find` listing. `doctor --json` shows `env: alpha` `pass` `2 worktrees consistent`. After
   `git -C alpha/api checkout --detach`, `env: alpha` is a `fail` with ``api on `HEAD` (expected `alpha`)`` and the
   remediation ``Run `winter ws init alpha` to reconcile worktrees.`` A dangling link `x-old` in a `.claude` extension link
   directory gives an `extension symlinks` `fail` naming its path. A `CLAUDE.md` alone gives an `AGENTS.md shim` `fail`
   `CLAUDE.md exists but AGENTS.md is missing`. In the human form every `[core]` group row comes before the other
   groups. A `find` listing taken after these runs, less the files the steps created, equals the one before them.
   Then add `doctor = "probe.sh"` to the workspace configuration, with a `#!/bin/sh` probe printing one `pass` and one
   `fail` JSON line, and `[env.ghost.vars]` `X = "1"` so an `env-vars` row appears. `doctor --json` gives the sources in
   the order `core`, `port`, `env-vars`, `project`, then `services`; human `doctor` prints `[project]` after `[port]` and
   `[env-vars]` and exits 1. Add a `[[provision.dependency]]` with `scope = "workspace"`, `apply = "true"`, and
   `project = "ghost"`: `doctor --json` gives two `provision` fails for that entry, the scope fault and then the
   undeclared project.

**Success.** Each exit and stream is as stated, a second `find` listing after steps 1 to 3 equals the first (no lock or
state file), the evidence is kept, and nothing runs against a real workspace or the checkout.

### `workspace:manual-repo-add`

Exercises `repo add` through the built binary. Use it when changing addition's checks, block layout, or command wiring.
Component and scenario tests cover the same contract automatically.

**Setup.** Build with `cargo build --workspace --locked`, then set `binary` to the absolute path of the resulting
`target/debug/winter-workspace`. Create a fresh temporary directory outside any real workspace; verify that no ancestor
holds `.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run.
Keep evidence in a sibling `evidence/` directory. Set `OTEL_SDK_DISABLED=true` for every invocation.

1. **Project add.** The shared file holds a comment line and one `[[project_repository]]`. Save a `find` listing of the
   workspace. Run `"$binary" repo add https://fixture.invalid/web.git --json`. Expect exit 0, the document
   `{"added": true, "kind": "project", "url": ...}` on stdout, and empty stderr. The file gains one block and keeps the
   comment; a second `find` listing differs only in that file: no `projects/` entry, no lock or state file.
2. **Local standalone.** Run
   `repo add git@fixture.invalid:tools/x.git --standalone --path tools/x --git-exclude a --git-exclude b --local`. Expect
   exit 0 and a created `.winter/config.local.toml`; `cmp` shows the shared file unchanged. `repo list --json` then
   lists both entries.
3. **Refusals preserve bytes.** Run a duplicate URL, `--standalone --pinned`, and, in a fresh shared file holding an
   inline `project_repository = [{ ... }]`, a plain add. Also run `--standalone --path via`, where `via` is a symbolic
   link (`ln -s tools/x workspace/via`) to the directory of the standalone step 2 declared. Each exits 1 with zero stdout bytes, and `cmp` shows every
   configuration file unchanged.

**Success.** The exits and streams are as stated, the before/after comparisons are kept as evidence, and nothing runs
against a real workspace.

### `workspace:manual-repo-remove`

Exercises `repo remove` against inline repository arrays and existing checkouts. Use it when changing removal's text
edit, file replacement, or command wiring. Component and executable tests cover the same contract automatically; this
exercise checks the built binary with disposable git repositories.

**Setup.** Build with `cargo build --workspace --locked`, then set `binary` to the absolute path of the resulting
`target/debug/winter-workspace`. Create a fresh temporary directory outside any real workspace; verify that no ancestor
holds `.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run.
Keep evidence in a sibling `evidence/` directory. Set `OTEL_SDK_DISABLED=true` for every invocation. Never use the
installed `winter`, a real remote, or an existing checkout or worktree as a fixture.

1. **Shared inline refusal.** Write this as `.winter/config.toml`:

   ```toml
   project_repository = [{ name = "api", url = "https://fixture.invalid/api.git" }, { name = "web", url = "https://fixture.invalid/web.git" }]
   ```

   Save a byte-for-byte copy in `../evidence/shared.before`. Run
   `OTEL_SDK_DISABLED=true "$binary" repo remove project/web --json >../evidence/stdout 2>../evidence/stderr`.
   Expect exit 1, zero stdout bytes, and a stderr diagnostic naming `project`, `.winter/config.toml`, and
   `not written as blocks`.
   `cmp .winter/config.toml ../evidence/shared.before` must exit 0. The URL is only configuration text; do not fetch it.
2. **Local inline refusal.** Replace the shared file with an empty file and put the same inline declaration in
   `.winter/config.local.toml`. Save both files in `../evidence/`. Run the same invocation with `--local --json`.
   Expect exit 1, zero stdout bytes (not a JSON success document), and a diagnostic naming `project`,
   `.winter/config.local.toml`, and `not written as blocks`. Compare both files with
   their saved copies using `cmp`: neither may change, including whitespace and comments.
3. **Checkout preservation.** In the temporary directory create a disposable local git repository with one committed
   file, clone it to `workspace/projects/docs`, and add a linked worktree using
   `git -C projects/docs worktree add -b probe ../../env/docs`. Use only this local repository as the remote. Remove
   the local configuration fixture and write a shared `[[project_repository]]` block with `name = "docs"` and `url`
   set to that remote's absolute path. Add a tracked modification and an untracked file in each checkout.

   Before removal, save `git -C <checkout> status --porcelain=v1 --untracked-files=all`,
   `git -C <checkout> show-ref`, and `git -C projects/docs worktree list --porcelain` in `../evidence/`, for both
   `projects/docs` and `env/docs`. Save copies of both checkout trees, including their `.git` directory or file, outside
   the workspace. Snapshot the disposable remote's refs too. Run
   `OTEL_SDK_DISABLED=true "$binary" repo remove project/docs >../evidence/stdout 2>../evidence/stderr`.
   Expect exit 0, stdout `Removed project repository docs` followed by a newline, and empty stderr. The configuration
   loses only the selected block. Repeat the git observations and compare with `cmp`; compare each checkout with its
   saved copy using `diff -r`. Both directories, all tracked and untracked contents, refs, dirty status, and linked
   worktree registration must remain unchanged; the remote's refs must also remain unchanged.

**Success.** Both refusals preserve configuration bytes and emit no stdout; the successful removal changes only the
configuration block, not the checkout or worktree state. Keep exit codes, streams, and before/after comparisons as
evidence. No command in this exercise runs against the real workspace.

### `workspace:manual-ws-fingerprint`

Exercises `ws fingerprint` through the built binary. Use it when changing the digest, the scratch index, the git
operations it runs, or the command wiring. Component tests cover the same contract automatically; this exercise checks
the built binary against disposable repositories.

**Setup.** Build with `cargo build --workspace --locked`, then set `binary` to the absolute path of the resulting
`target/debug/winter-workspace`. Create a fresh temporary directory outside any real workspace; verify that no ancestor
holds `.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this
run: `workspace/` is a git repository whose committed file declares one `[[standalone_repository]]` named `tools`, and
`workspace/tools` is a clone of a local bare repository made in the temporary directory. Keep evidence in a sibling
`evidence/` directory, and set `TMPDIR` to an empty `evidence/tmp/`. Set `OTEL_SDK_DISABLED=true` for every invocation.
Use no real remote and no existing checkout.

1. **Digest line.** Run `"$binary" ws fingerprint`. Expect exit 0, one line of 64 lowercase hex characters, and empty
   stderr.
2. **JSON.** Run it with `--json`. Expect `digest` equal to that line, and `workspace` and `standalones` entries holding
   `name`, `commit`, `tree`, and `dirty`. Recompute the digest from the trees of the
   document: write `{"standalones":[{"name":..,"tree":..}],"version":1,"workspace":<tree>}` with keys sorted and no
   whitespace (`jq -S -c` does), and take its `sha256sum`; it must give the same value.
3. **Read-only.** Save `sha256sum` and `stat -c %y` of `.git/index`, and `git show-ref`, of both repositories. Run the
   command again and compare: all are unchanged, and `evidence/tmp/` is empty.
4. **Tracked content only.** An untracked file in the root leaves the digest unchanged. A staged edit to a tracked file
   changes it, and `dirty` becomes true.
5. **Missing checkout.** Move the `tools` checkout away. Expect exit 1, zero stdout bytes, and a stderr that holds
   `cannot fingerprint tools: <path> does not exist`.

**Success.** The exits and streams are as stated, and the before/after comparisons are kept as evidence. No command in
this exercise runs against the real workspace.

### `workspace:manual-ws-update`

Exercises `ws update` through the built binary. Use it when changing the re-pin flow, the freeze flow, the selection of standalones, the
rows or events the command writes, or the command wiring. Component tests cover the same contract automatically; this
exercise checks the built binary against disposable repositories.

**Setup.** Build with `cargo build --workspace --locked`, then set `binary` to the absolute path of the resulting
`target/debug/winter-workspace`. Create a fresh temporary directory outside any real workspace; verify that no ancestor
holds `.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run:
it declares one `[[standalone_repository]]` with `name = "lib"` and `ref = "v1"`, and `workspace/lib` is a clone of a
local bare repository made in the temporary directory, whose history has two commits, tagged `v1` and `v2`. Keep
evidence in a sibling `evidence/` directory. Set `OTEL_SDK_DISABLED=true` for every invocation. Use no real remote and
no existing checkout.

1. **Re-pin.** Run `"$binary" ws update`. Expect exit 0 and, on stdout, `→ pulling`, `[standalone/lib] re-pinned →`
   followed by 8 hex characters, a blank line, and `✓ pull complete`. `.winter/config.lock` now holds an entry for
   `lib`, and `HEAD` of the clone is `v1`.
2. **Up to date.** Save a copy of the lock and run the command again. Expect `[standalone/lib] up to date`, and `cmp`
   shows the bytes of the lock unchanged.
3. **JSON.** Change the ref to `v2` and run with `--json`. Each line of stdout parses with `jq`. Expect `pull_started`,
   then `repo_synced` whose `result` is `re_pinned`, then `pull_completed` whose `success` is true. `HEAD` is `v2`.
4. **Dirty checkout.** Change the ref back to `v1` and modify a tracked file that the two tags hold alike. Without
   `--autostash`: exit 1, stderr holds `[standalone/lib] pin error: refusing to re-pin 'lib'`, and `HEAD` is unchanged.
   With `--autostash`: exit 0 and `re-pinned`, `git diff` still shows the modification, and `git stash list` is empty.
5. **Refused names.** Run `ws update nope`, then `ws update a/b`. Each exits 1 with zero stdout bytes, and stderr names
   the pattern.
6. **Nothing else changed.** Save `git show-ref` of the bare repository before the first step and after step 5: it is
   unchanged, and nothing outside `workspace/` changed.

The freeze steps use a second `[[standalone_repository]]` named `tools`, with no `ref` and a comment line on the block
after it, cloned from its own local bare repository. Save a copy of `config.toml` first.

7. **Freeze.** Run `"$binary" ws update --freeze`. Expect exit 0, `[standalone/lib] already pinned @ v1`,
   `[standalone/tools] pinned →` followed by 8 hex characters, and `✓ pull complete`. `diff` against the saved copy
   shows exactly one added line, `ref = "<40 hex>"`, after the last key of `tools`, with the comment still below it. The
   lock entry for `tools` has `kind = "commit"`, and `HEAD` and `git show-ref` of the `tools` clone are unchanged.
8. **Frozen again.** Run it again. Expect `already pinned @ <40 hex>` for `tools`, and `cmp` shows both files unchanged.
9. **Dirty freeze.** Remove the `ref` line of `tools` and modify a tracked file in `tools`. `--freeze` exits 1 and
   stderr holds `[standalone/tools] refused:` and `uncommitted changes`. `--freeze --force` exits 0 with `pinned`.
10. **Freeze JSON.** Run `--freeze --json`. Each line parses with `jq`, and each `repo_synced` has a `result` of
    `pinned`, `already_pinned`, or `refused`.
11. **Usage errors.** `ws update --force` and `ws update --freeze --autostash` each exit 2, stderr gives the rule's
    wording, and nothing changed.
12. **Remotes unchanged.** `git show-ref` of both bare remotes is unchanged from before the first step.

**Success.** The exits and streams are as stated, and the before/after comparisons are kept as evidence. No command in
this exercise runs against the real workspace.

### `workspace:manual-ws-init`

Exercises bare workspace reconciliation, concurrent invocations, recovery after interruption, the creation of a feature
environment, the reconciliation of every environment, and the nested step of a nested project. Use it when changing
bootstrap orchestration, `ws init`, `ws init <env>`, `ws init --all`, `env_create`, `nested/delegate`, the exclude
lines of extensions, `hooks.rs`, `scripts.rs`, the projection or retraction of extension skills or agents,
`AGENTS.winter.md`, or its served guidance. This is a Linux/Bash exercise using `setsid`,
`ps`, and `jq` for manual supervision and JSON inspection. No service is needed. Never install the binary, run it in the
development workspace, or use real remotes. Automated coverage remains in the unit, component, and executable tiers;
this method is not new recorded-reference parity.

**Verification plan.** Include this manual method when planning workspace skill projection or interrupted-bootstrap
recovery, alongside the applicable automated methods. Read-only work returns a plan for an authorized run, not a claim
that runtime verification passed. The plan must identify:

- The absolute path to the freshly built binary, resolved in the checkout before changing directory (the setup uses
  `binary=$(realpath target/debug/winter-workspace)`). Invoke `"$binary"` from the isolated fixture workspace, never
  the installed `winter` or a checkout-relative executable path after changing directory.
- The setup's local bare remotes, scrubbed/pinned environment, checked scratch ancestry, and evidence directory outside
  each fixture workspace.
- The applicable cases below, including projection for a projection change and the readiness-qualified, reserved
  process-group SIGINT and restart procedure for recovery. Automated component tests do not replace these CLI exercises.
- The exits, both streams, state comparisons, and recovery evidence to retain, distinguishing planned checks from
  observed results.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run;
the fixture helper gives each case its own such directory. After the repository bootstrap, run the following from
the checkout. In a managed feature
environment, complete its provision step first. Keep this shell for the exercise. Do not enable `set -e`: expected
failures must have their exit codes captured.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git)
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}")
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-ws-init.XXXXXX")
mkdir -p "$tree"/{bin,home/.config,cache,tmp,git-template,remotes,evidence}
evidence=$tree/evidence
printf '[url "%s/remotes/"]\n\tinsteadOf = https://fixture.invalid/\n' "$tree" >"$tree/gitconfig"
pin=(env -i
  "PATH=$tree/bin:$(dirname "$git_bin"):/usr/bin:/bin"
  "HOME=$tree/home" "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache"
  "TMPDIR=$tree/tmp" "GIT_CONFIG_GLOBAL=$tree/gitconfig" GIT_CONFIG_NOSYSTEM=1
  "GIT_TEMPLATE_DIR=$tree/git-template" "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  GIT_AUTHOR_DATE=2001-01-01T00:00:00+0000 GIT_COMMITTER_DATE=2001-01-01T00:00:00+0000
  TZ=UTC LC_ALL=C.UTF-8 LANG=C.UTF-8 NO_COLOR=1 TERM=dumb COLUMNS=80 LINES=24 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" "$git_bin" "$@"; }
for name in api healthy tools; do
  g init -b main "$tree/seed-$name"
  printf 'fixture\n' >"$tree/seed-$name/README"
  test "$name" != healthy || printf '# fixture extension\n' >"$tree/seed-$name/winter-ext.toml"
  g -C "$tree/seed-$name" add .
  g -C "$tree/seed-$name" commit -m seed
  g -C "$tree/seed-$name" tag v1
  g clone --bare "$tree/seed-$name" "$tree/remotes/$name.git"
  g -C "$tree/remotes/$name.git" show-ref >"$evidence/remote-$name.before"
done
fixture() {
  ws=$tree/$1/workspace
  mkdir -p "$ws/.winter"
  cat >"$ws/.winter/config.toml" <<'TOML'
prefix = "probe"
[[project_repository]]
name = "api"
url = "https://fixture.invalid/api.git"
cmd = ["printf 'api-ready\\n'"]
[[standalone_repository]]
name = "tools"
url = "https://fixture.invalid/tools.git"
path = "tools"
TOML
  if test "${2:-git}" = git; then
    g init -b main "$ws"
    mkdir -p "$ws/.git/info"
    g -C "$ws" add .winter/config.toml
    g -C "$ws" commit -m fixture
  fi
}
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" "$binary" "$@") \
    >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
snapshot() {
  (cd "$ws" && find . -type f -print0 | sort -z | xargs -0 -r sha256sum)
}
```

The `pin` array reproduces `crates/test-support/src/env.rs`'s whole environment, not additions to the caller's
environment. All Git and binary invocations below use it. Fixture URLs are rewritten to the seeded local bare remotes;
do not substitute network URLs. Check every setup command succeeded before proceeding.

**First run and repeat.**

```bash
fixture first
run first-json ws init --json
cp "$ws/.git/info/exclude" "$evidence/exclude.before"
stat -c '%i %s %y %z' "$ws/.git/info/exclude" >"$evidence/exclude.stat.before"
run repeat-text ws init
cmp "$evidence/exclude.before" "$ws/.git/info/exclude"
stat -c '%i %s %y %z' "$ws/.git/info/exclude" >"$evidence/exclude.stat.after"
cmp "$evidence/exclude.stat.before" "$evidence/exclude.stat.after"
g -C "$ws/projects/api" rev-parse HEAD >"$evidence/api.head"
g -C "$ws/tools" rev-parse HEAD >"$evidence/tools.head"
g -C "$ws" status --porcelain=v1 --untracked-files=all >"$evidence/first.status"
```

Both runs exit 0; status is empty. Compare the HEADs to the corresponding seeded `v1` commits. The first run clones
both repositories. The repeat clones nothing, reruns `api-ready`, and neither replaces nor writes the exclude file.
Inspect its exact block markers (`# >>> NAME (managed by winter)` / `# <<< NAME`): one each for
`winter-dir/projects` (`/projects/`), `winter-workspace/artifacts` (`/.winter/logs/`), `winter-config`
(`.winter/config/**/*.local.*`), `tools` (`/tools/`), and `winter-workspace/workspace-skills`. The last holds
six paths: under each of `.claude` and `.codex`, the `skills` directory holds patterns `probe-*` and `probe`;
under `.opencode`, the `skill` directory holds the same two patterns. It has no success event.

Parse JSON stdout one line at a time (not as one document):

```bash
while IFS= read -r line; do
  printf '%s\n' "$line" | jq -e '
    {target_started: ["target"], target_completed: ["target","success"],
     repo_action: ["repo","location","action","detail"], repo_error: ["repo","error"],
     cmd_started: ["repo","command"], cmd_output_line: ["repo","line"],
     cmd_completed: ["repo","command","returncode"]} as $fields |
    (keys | sort) == (($fields[.type] + ["type"]) | sort)' || exit 1
done <"$evidence/first-json.stdout"
jq -s -e '
  ([.[] | select(.type == "target_started") | .target] == ["projects/","standalone/"]) and
  all(.[] | select(.type == "target_completed"); .success)
' "$evidence/first-json.stdout"
```

Projects complete before standalones start; repository-local order is clone/exists, excludes if changed, commands,
then pin if applicable. Cross-repository interleaving is permitted. JSON has no human rows and no stderr on success.
Human stdout has target/action/command/output rows; successful command completion adds no row.

**Failure, ownership, and modes.** Use `fixture NAME` for each independent case below, so faults do not contaminate
later cases. Edit only that scratch fixture. Capture each invocation with `run NAME ws init --json`, then repeat
failures without `--json` to check stderr routing. Save changed files before and after with `cp`, `snapshot`, and
`stat` as above.

| Case and exact fixture change | Required observation |
| --- | --- |
| Failure continuation: replace `printf 'api-ready\\n'` in the config with `exit 7`; append a `[[project_repository]]` named `healthy`, URL `https://fixture.invalid/healthy.git`, and `cmd = ["printf 'healthy-ready\\n'"]`. Write `AGENTS.md` containing `<!-- >>> winter-workspace/safety (managed by winter) -->`, `old`, `<!-- <<< winter-workspace/safety -->`, and `user tail`, each on its own line. | Exit 1; `api` reports command returncode 7 and failed/unattempted step accounting; projects completes false. Healthy and tools still clone, healthy prints its marker, finalization writes the eligible blocks, safety refresh reports `agents_md_updated`, and `user tail` remains. Human error, failed-target, and nonzero command-completion rows are on stderr. Restore api's successful command and expect exit 0. |
| Retraction: after a successful baseline, remove the entire `[[standalone_repository]]` block and rerun. | Tools' checkout and HEAD remain; only its eligible block disappears, unrelated managed blocks remain. `winter-extensions` reports `cleared`; standalone target is skipped, but finalization runs. With the healthy project extension declared as above, instead expect its `healthy` block containing `/projects/healthy/` to remain and the detail to report remaining names. |
| Unowned safety: write `user rules` to `AGENTS.md`; also try a fresh fixture with no `AGENTS.md`. | Exit 0; bytes remain identical, or file remains absent; no safety action and no `CLAUDE.md` creation. |
| Safety conflict: write only the safety begin marker and `old` with no end marker. | Exit 1 after both targets; error names workspace and `AGENTS.md`; bytes unchanged. |
| Projects only: remove the standalone block before the first run. | Exit 0; `winter-config` exists; no standalone target and no `winter-extensions` action. |
| Adoption disabled: insert `adopt_extensions = "none"` before the first table header. | Exit 0; tools still clones, `winter-config` exists, but no tools block and no `winter-extensions` action. Add a stale simple-name block manually and rerun: it is preserved. |
| Non-Git root: use `fixture nongit nongit`. | Both HEADs exist after exit 0; no `.git`, exclude file, or workspace-exclude action is created at the root. |
| Initial configuration failure: replace config with `prefix = [`; separately run from an empty directory below `$tree` with no workspace ancestor. | Exit 1 before any target event or writes; compare snapshots. |
| Finalization failure alone: add `cmd = ["mv ../.git/info/exclude ../.git/info/exclude.saved; mkdir ../.git/info/exclude"]` to tools' block. | Projects completes successfully; finalization fails with `winter-extensions`, exit 1, yet the outdated owned safety block from the first case is refreshed. Remove the fault command and restore exclude by removing the empty directory and moving the saved file back before rerunning. |
| Overrides naming no agent: use `fixture overrides`; insert `adopt_extensions = "all"` before the first table header; append `[model_tiers.deep]` with `claude = "opus"`, and `[agent_model_overrides]` with `alpha = "deep"` and `ghost = "deep"`. Run `run base ws init --json` to clone `tools`, then write `$ws/tools/agents/alpha.md` holding `---`, `description: probe`, `---`, and `body`, each on its own line. Run `run overrides-json ws init --json` and `run overrides-text ws init`. Then overwrite `alpha.md` with `printf '\377'` and run both again. | The base run and the two `overrides-*` runs over the readable `alpha.md` exit 0. `deep` names only `claude`, so `alpha` has no Codex model: each of those two runs also has one `agent_render_warning` of `tools` naming `alpha`, before the override warning, writes no `tools-alpha` copy, and prints one warning-level log record on stderr naming `alpha`. In the base run, the warning names `'alpha', 'ghost'` and comes after the `winter-extensions` exclude events and before `target_completed` `standalone/`. The JSON of `overrides-json` holds exactly one `repo_action` with `action` `agent_override_warning`, `repo` `agent_model_overrides`, `location` `""`, and a detail naming `'ghost'` alone, before `target_completed` `standalone/` with `success` true. The text run prints `[agent_model_overrides] agent_override_warning …` on stdout and only that warning record on stderr. With the non-UTF-8 `alpha.md`, each run exits 1 with one `repo_error` of `tools` naming the file, and the warning names `'alpha', 'ghost'`. The JSON run's stderr is one line, the overrides check's record naming the file; the text run's stderr is the `[tools] ERROR: …` row of that `repo_error`, then that record, then `✗ standalone/ failed`. |

For the finalization-failure case, use the explicit `tools` path from `fixture` and add the outdated safety block
before running. Its command changes only the scratch root's exclude after the projects target finishes. Do not use
permission-based faults that can silently succeed as root.

**Extensions.** After **Setup**, in a fixture of its own. A local `kit` remote holds an extension whose manifest names
its prefix and one `[excludes]` path, an `index.md` entry point, the skills `a` and `b`, and the agent `rev`.

```bash
g init -b main "$tree/seed-kit"
printf 'prefix = "kit"\n[excludes]\npaths = ["build"]\n' >"$tree/seed-kit/winter-ext.toml"
printf '# kit\n' >"$tree/seed-kit/index.md"
kit_src=$tree/seed-kit/skills
for skill in a b; do
  mkdir -p "$kit_src/$skill"
  printf -- '---\ndescription: %s\n---\nbody\n' "$skill" >"$kit_src/$skill/SKILL.md"
done
mkdir -p "$tree/seed-kit/agents"
printf -- '---\ndescription: rev\n---\nReview the change.\n' >"$tree/seed-kit/agents/rev.md"
g -C "$tree/seed-kit" add .
g -C "$tree/seed-kit" commit -m seed
g clone --bare "$tree/seed-kit" "$tree/remotes/kit.git"
g -C "$tree/remotes/kit.git" show-ref >"$evidence/remote-kit.before"
fixture ext
cat >>"$ws/.winter/config.toml" <<'TOML'
[[standalone_repository]]
name = "kit"
url = "https://fixture.invalid/kit.git"
path = "kit"
TOML
block() { sed -n "/^# >>> $1 (managed by winter)\$/,/^# <<< $1\$/p" "$ws/.git/info/exclude"; }
run ext-first ws init --json
block kit >"$evidence/ext-kit.first"
cp "$ws/AGENTS.winter.md" "$evidence/ext-context.first"
run ext-repeat ws init --json
sed -i '/^path = "kit"$/a extension = false' "$ws/.winter/config.toml"
run ext-optout ws init --json
block kit >"$evidence/ext-kit.optout"
cmp "$evidence/ext-context.first" "$ws/AGENTS.winter.md"
sed -i '/^extension = false$/d' "$ws/.winter/config.toml"
run ext-readopt ws init --json
block kit | cmp - "$evidence/ext-kit.first"
printf -- '---\ndescription: [\n---\nbody\n' >"$ws/kit/agents/rev.md"
run ext-agent-warning ws init
g -C "$ws/kit" checkout -- agents/rev.md
run ext-agent-restored ws init --json
printf 'excludes = "x"\n' >"$ws/kit/winter-ext.toml"
run ext-malformed ws init --json
block kit >"$evidence/ext-kit.malformed"
cmp "$evidence/ext-context.first" "$ws/AGENTS.winter.md"
g -C "$ws/kit" checkout -- winter-ext.toml
skills() {
  for d in .claude/skills .codex/skills .opencode/skill .claude/agents .codex/agents .opencode/agent; do
    ls -d "$ws/$d"/kit-* 2>/dev/null
  done
}
skills >"$evidence/ext-skills.before-none"
sed -i '1i adopt_extensions = "none"' "$ws/.winter/config.toml"
sed -i '/^path = "kit"$/a extension = false' "$ws/.winter/config.toml"
run ext-none ws init --json
skills | cmp - "$evidence/ext-skills.before-none"
sed -i '/^adopt_extensions = "none"$/d; /^extension = false$/d' "$ws/.winter/config.toml"
cp "$ws/.winter/config.toml" "$evidence/ext-config.before-removed"
sed -i '/^\[\[standalone_repository\]\]$/{N;/name = "kit"/{N;N;d}}' "$ws/.winter/config.toml"
run ext-removed ws init --json
skills | cmp - "$evidence/ext-skills.before-none"
cp "$evidence/ext-config.before-removed" "$ws/.winter/config.toml"
run ext-restored ws init --json
test ! -e "$ws/CLAUDE.winter.md"
```

Read each run's `winter-extensions` and `kit` events with
`jq -c 'select(.repo == "winter-extensions" or .repo == "kit")'`.

- `ext-first` exits 0 with `exclude_block_created` for `kit` and `tools` and `agents_winter_updated` with the detail
  `kit`, and one `skill_created` of `kit` for each of `kit-a` and `kit-b` under `.claude/skills`, `.codex/skills`, and
  `.opencode/skill`, where the six entries now are. `ext-kit.first` holds `/kit/`, the nine globs of the prefix, and `/build`, in that order. The globs are the
  patterns `kit-*` and `kit` in the `skills` directory of `.claude`, then of `.codex`, and in the `skill` directory of
  `.opencode`, then `kit-*` in the `agents` directory of `.claude` and of `.codex` and in the `agent` directory of
  `.opencode`. `ext-context.first` is `# Path notation resolution`, a blank
  line, and `- **kit**: @kit/index.md`. It also has one `agent_created` of `kit` for each of
  `.claude/agents/kit-rev.md`, `.codex/agents/kit-rev.toml`, and `.opencode/agent/kit-rev.md`, three regular files.
- `ext-repeat` exits 0 with no `exclude_block_*`, no `skill_*`, no `agent_*`, and no `agents_winter_updated` event.
- `ext-optout` exits 0 with `exclude_block_updated` for `kit`, one `skill_removed` of `kit` for each of the six
  entries and one `agent_removed` for each of the three agent copies, none of which remains, and no
  `agents_winter_updated`; `ext-kit.optout` holds `/kit/` alone, and
  `AGENTS.winter.md`, whose last row is withdrawn, is still there and unchanged.
- `ext-readopt` exits 0 with `exclude_block_updated` for `kit`, one `skill_created` for each of the six entries and
  three `agent_created` again, and the block is `ext-kit.first` again.
- `ext-agent-warning`, run in text mode over a `rev.md` whose frontmatter does not parse, exits 0. Its stdout has one
  `[kit] agent_parse_warning …` line and an `agent removed` line for each of the three
  copies, none of which remains; its stderr is exactly one line, the warning-level log record, which names `kit/agents/rev.md`.
  `ext-agent-restored` exits 0 with three `agent_created` of `kit`.
- `ext-malformed` exits 1 with five `repo_error`s of `kit` that start `[excludes] is malformed`: the skill pass's, the
  agent pass's, and the exclude step's before any `winter-extensions` event, then `exclude_block_updated` for `kit`,
  then the context file's, then, after `target_completed` `standalone/` with `success` false, the workspace hook
  step's; the six `kit-` entries and the three agent copies
  stay, `ext-kit.malformed` holds `/kit/` alone, and `AGENTS.winter.md` is
  unchanged.
- `ext-none`, with `adopt_extensions = "none"` and `kit` opted out, exits 0 with no `skill_*` or `agent_*` event, and
  the six `kit-` entries and the three agent copies stay.
- `ext-removed`, with `kit`'s entry removed, exits 0 with no `skill_removed` or `agent_removed`, and the six `kit-`
  entries and the three agent copies stay.
  `ext-restored`, with the configuration restored, exits 0.
- No `CLAUDE.winter.md` is created, and `remote-kit.before` matches the remote afterwards.

**Workspace hooks.** After **Setup**, in a fixture of its own. Two local standalones without a URL, `hk` and `bad`,
are extensions whose manifests declare `on_workspace_reconcile`. `hk`'s hook reads one stdin line and logs it with its
working directory, the git prompt variable, and the ambient `WINTER_ENV`; `hpin` is `pin` without
`GIT_TERMINAL_PROMPT`.

```bash
fixture hooks
printf '[[standalone_repository]]\nname = "hk"\n[[standalone_repository]]\nname = "bad"\n' >>"$ws/.winter/config.toml"
for e in hk bad; do
  g init -b main "$ws/$e"
  printf '[hooks]\non_workspace_reconcile = "hook"\n' >"$ws/$e/winter-ext.toml"
  g -C "$ws/$e" add . && g -C "$ws/$e" commit -m seed
done
printf '#!/bin/sh\nread line\nprintf "%%s|%%s|%%s|%%s\\n" "$line" "$PWD" "${GIT_TERMINAL_PROMPT-unset}" "$WINTER_ENV" >>"%s"\necho hk-says-hi\n' \
  "$tree/hook.log" >"$ws/hk/hook"
printf '#!/bin/sh\nexit 0\n' >"$ws/bad/hook"
chmod +x "$ws/hk/hook" "$ws/bad/hook"
hpin=(); for a in "${pin[@]}"; do test "$a" = GIT_TERMINAL_PROMPT=0 || hpin+=("$a"); done
hrun() {
  local label=$1 input=$2; shift 2
  (cd "$ws" && printf '%s\n' "$input" | "${hpin[@]}" WINTER_ENV=ambient "$binary" "$@") \
    >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
hrun hook-text answer ws init
hrun hook-json second ws init --json
printf '#!/bin/sh\necho broken; exit 3\n' >"$ws/bad/hook"
hrun hook-fail third ws init
printf '#!/bin/sh\nexit 0\n' >"$ws/bad/hook"
cp "$tree/hook.log" "$evidence/hook.log.before-env"
hrun hook-env x ws init feat
hrun hook-all fourth ws init --all --json
```

- `hook-text` exits 0. After `✓ standalone/ done`, and before any `AGENTS.md` safety row, it prints, for `hk` then
  `bad`, `[<name>] $ hook on_workspace_reconcile`, then `hk`'s `[hk] hk-says-hi`, then `[<name>] on_workspace_reconcile
  ran`.
- `hook-json` exits 0 with, per extension in that order, `cmd_started` with the command `hook on_workspace_reconcile`,
  `cmd_completed` with return code 0, and `repo_action` `hook_ran` whose location is `$ws` and whose detail is
  `on_workspace_reconcile`, all after `target_completed` `standalone/`. No target is opened for the hooks.
- `hook-fail` exits 1; `hk` still runs, `[bad] broken` is printed, and stderr holds
  `[bad] ERROR: hook on_workspace_reconcile exited with code 3`.
- `hook-env` exits 0 with no hook row, and `hook.log` matches `hook.log.before-env`.
- `hook-all` exits 0, runs each hook once, and its last `hook_ran` precedes `target_started` `feat`.
- `hook.log` holds one line per bare or `--all` run, in order: the piped line, `$ws`, `unset`, and `ambient`.

**All hook phases.** Use a fresh `fixture phases`. Declare local standalone extensions `a`, `b`, and `c`, in that
order, each a git repository as in **Workspace hooks**. Give `a` all three hooks, each an executable script that
appends its phase, `$PWD`, and all `WINTER_*` variables to a log under `$tree`. Compare `WINTER_WORKSPACE_DIR` to
`$ws`, the index to `$ws/.winter/state.toml`, and `WINTER_EXT_DIR` to `$ws/a`. Capture each run's exit and streams with
`run`.

- Bare `ws init` logs `on_workspace_reconcile` once at `$ws`.
- `ws init alpha` logs only `on_env_init` at `$ws/alpha`, with `alpha` and its recorded index.
- `ws init --all` logs the workspace hook once, then `on_env_init` once for each environment, at its directory and
  with its recorded name and index.
- Give `b` an `on_env_init` hook that prints a line and exits 3; leave `c` without that hook. `ws init alpha` prints
  `a`'s hook start, output and success, then `b`'s start and output. Stderr reports `b`'s exit 3 and the failed target;
  the invocation exits 1. No hook starts for `c`.
- Set `adopt_extensions = "none"` at the top of the fixture configuration and repeat bare `ws init`, `ws init alpha`,
  and `ws init --all`. Each exits 0 and adds nothing to the log or hook events.

**Pinned state and concurrent runs.** Use a separate fresh `fixture concurrent`; add `ref = "v1"` inside the standalone
block. Lock creation is an intentional tracked artifact, not part of the clean-root assertion above. Replace api's
`cmd` with the following TOML line, a causal two-party barrier:

```toml
cmd = ["mkdir -p ../../barrier; if mkdir ../../barrier/one 2>/dev/null; then :; else mkdir ../../barrier/two; fi; printf 'overlap-ready\\n'; i=0; until test -d ../../barrier/two; do i=$((i+1)); test $i -lt 300 || exit 9; sleep 0.1; done"]
```

Preclone api using `g clone https://fixture.invalid/api.git "$ws/projects/api"` (first `mkdir -p "$ws/projects"`),
so both invocations reach this command rather than losing the barrier participant to a clone race.

```bash
run concurrent-a ws init --json & a=$!
run concurrent-b ws init --json & b=$!
wait "$a"; wait "$b"
# Restore api's original successful cmd before the recovery run.
run concurrent-third ws init --json
cp "$ws/.winter/config.lock" "$evidence/lock.before"
run pinned-repeat ws init --json
cmp "$evidence/lock.before" "$ws/.winter/config.lock"
```

Both barrier directories and both readiness events must exist; a timeout is a failed exercise, not concurrency
evidence. Both initial exits are 0, or one is 1 solely for the permitted tools destination/clone race. Unrelated Git
contention is not allowed. The third and repeat exit 0. Inspect excludes for exactly one of every expected block and
the lock for exactly one tools record, with tag `v1`'s commit. Every seeded checkout has HEAD. A held pin may report
`pinned` again but must not rewrite the lock. Retain separate streams and exits for both processes.

**Interrupt/restart.** Use `fixture interrupt`. Replace api's command with
`cmd = ["printf 'interrupt-ready\\n'; exec sleep 300"]`. The following manual supervisor keeps a session leader
alive until explicitly released, reserving its process-group ID throughout signalling. Its binary runs in the
foreground, so it does not inherit the ignored SIGINT of an asynchronous shell command. Do not turn this into a test
that sends SIGINT; tests forbid that. Run this block in the same setup shell:

```bash
cat >"$tree/interrupt.sh" <<'SH'
#!/bin/bash
binary=$1 ws=$2 evidence=$3
# setsid starts a new session; this shell stays its leader until the release FIFO is written.
trap ':' INT
cd "$ws" || exit 1
printf '%s\n' "$$" >"$evidence/interrupt.leader"
"$binary" ws init --json >"$evidence/interrupt.stdout" 2>"$evidence/interrupt.stderr"
printf '%s\n' "$?" >"$evidence/interrupt.exit"
IFS= read -r release <"$evidence/interrupt.release"
SH
mkfifo "$evidence/interrupt.release"
# Keep the FIFO open without blocking. Do not pass this descriptor to the supervisor.
exec {release_fd}<>"$evidence/interrupt.release"
# Job control resets SIGINT for the launched job. setsid --fork then creates a separate session.
set -m
"${pin[@]}" setsid --fork --wait bash "$tree/interrupt.sh" "$binary" "$ws" "$evidence" \
  {release_fd}>&- &
launcher=$!
set +m
deadline=$((SECONDS+30))
until test -s "$evidence/interrupt.leader"; do
  test "$SECONDS" -lt "$deadline" || { echo 'No leader; retain tree'; break; }
  sleep .05
done
group=$(cat "$evidence/interrupt.leader")
leader_start=$(awk '{print $22}' "/proc/$group/stat")
owned_group() {
  test -n "$group" && test "$group" -gt 1 &&
  test "$(awk '{print $22}' "/proc/$group/stat" 2>/dev/null)" = "$leader_start" &&
  test "$(ps -o sid= -p "$group" | tr -d ' ')" = "$group" &&
  test "$(ps -o pgid= -p "$group" | tr -d ' ')" = "$group" &&
  test "$group" != "$(ps -o pgid= -p "$$" | tr -d ' ')"
}
deadline=$((SECONDS+30))
until jq -e 'select(.type == "cmd_output_line" and .line == "interrupt-ready")' \
    "$evidence/interrupt.stdout" >/dev/null 2>&1; do
  test "$SECONDS" -lt "$deadline" || { echo 'No readiness; retain tree'; break; }
  sleep .05
done
# Require readiness again; a timed-out loop must never authorize SIGINT.
jq -e 'select(.type == "cmd_output_line" and .line == "interrupt-ready")' \
  "$evidence/interrupt.stdout" >/dev/null &&
  owned_group && kill -INT -- "-$group"
deadline=$((SECONDS+10))
until test -s "$evidence/interrupt.exit"; do
  test "$SECONDS" -lt "$deadline" || { echo 'No exit; use failure cleanup below'; break; }
  sleep .05
done
cat "$evidence/interrupt.exit"                 # must be 1
printf 'aborted\n' | cmp - "$evidence/interrupt.stderr"
# Wait for every member other than the reserved leader to disappear, including zombies.
deadline=$((SECONDS+10))
while ps -eo pid=,sid= | awk -v g="$group" '$2 == g && $1 != g {found=1} END {exit !found}'; do
  test "$SECONDS" -lt "$deadline" || { echo 'Survivor; use failure cleanup below'; break; }
  sleep .05
done
ps -eo pid=,ppid=,pgid=,sid=,stat= >"$evidence/interrupt.processes"
# Only on success, with no other session member remaining:
if test "$(cat "$evidence/interrupt.exit")" = 1 &&
   ! ps -eo pid=,sid= | awk -v g="$group" '$2 == g && $1 != g {found=1} END {exit !found}'; then
  printf 'release\n' >&"$release_fd"
  group=                         # never signal this ID after releasing the leader
  deadline=$((SECONDS+10))
  while ps -o stat= -p "$launcher" | grep -q '^[[:space:]]*[^Z[:space:]]'; do
    test "$SECONDS" -lt "$deadline" || { echo 'Launcher survived; retain tree'; break; }
    sleep .05
  done
  if ! ps -o stat= -p "$launcher" | grep -q '^[[:space:]]*[^Z[:space:]]'; then
    wait "$launcher"
  fi
fi
exec {release_fd}>&-
```

Do not proceed after any failed observation. If the leader is still held and cleanup is needed, first call
`owned_group` and only on success send `kill -KILL -- "-$group"` once, then clear `group`. Observe the launcher
with `ps -o stat= -p "$launcher"` for at most ten seconds; call `wait "$launcher"` only after it is absent or a
zombie. If it or descendants survive, report failure and retain the tree, rather than waiting forever or sending
another signal to a possibly reused ID. On success the binary was reaped by its supervisor; orphaned children must
have disappeared through the host's reaper before the leader is released. The final `wait` reaps the owned launcher.
The bounded readiness polling is observation, not a sleep-based assumption that the child is ready.
Replace the slow command with the original successful command, then `run restart ws init --json`. Expect exit 0,
both checkout HEADs, no duplicate blocks or lock entries, and the successful command marker. Never send a signal to
`0`, `-1`, an inferred process name, or any other environment's process group.

**Discovery and refusal.** In the recovered fixture:

```bash
run help ws init --help
snapshot >"$evidence/refusal.before"
run all-refused ws init alpha --all
snapshot >"$evidence/refusal.after"
cmp "$evidence/refusal.before" "$evidence/refusal.after"
run context-ws context ws
run context-init context ws/init
```

Help and context exit 0; `all-refused`, a target given with `--all`, exits 1 with the refusal on stderr and no
reconciliation events or state changes. `context ws` points to `ws/init`; that topic describes targets, `--all`, ordered
repository steps, repeat commands, failure exits, refresh ownership, the extension blocks and `AGENTS.winter.md`, and
the work reconciliation leaves out. It names no unsupported command form as implemented. Run
`workspace:manual-registration` separately in its own disposable scratch checkout; retain that method's evidence too.
Broken-output termination and stopped admission/joining are checked by the executable and component methods, not by
sending more signals here.

**Feature environment.** After **Setup**, in a fixture of its own:

```bash
fixture env
run env-bare ws init
run env-first ws init alpha
cp "$ws/.git/info/exclude" "$evidence/env-exclude.first"
cp "$ws/.winter/state.toml" "$evidence/env-state.first"
g -C "$ws/alpha/api" symbolic-ref --short HEAD >"$evidence/env-api.branch"
run env-repeat ws init alpha
cmp "$evidence/env-exclude.first" "$ws/.git/info/exclude"
run env-json ws init alpha --json
jq -c '[.type, .action]' "$evidence/env-json.stdout" >"$evidence/env-json.events"
cp "$ws/.winter/state.toml" "$evidence/env-state.before"
ls -A "$ws" >"$evidence/env-ls.before"
run env-workspace ws init workspace
run env-hidden ws init .hidden
run env-slash ws init a/b
run env-all ws init alpha --all
cmp "$evidence/env-state.before" "$ws/.winter/state.toml"
ls -A "$ws" | cmp "$evidence/env-ls.before" -
fixture env-missing
run env-missing ws init beta
cp "$ws/.winter/state.toml" "$evidence/env-missing.state"
```

- `env-bare` exits 0 and leaves `projects/api`.
- `env-first` exits 0 with the rows `→ alpha`, `[winter] workspace excludes updated: /alpha/`, `[api] worktree created
  at …/alpha/api`, `[api] $ printf …`, `[api] api-ready`, and `✓ alpha done`. `env-api.branch` holds `alpha`,
  `env-state.first` records `alpha` under `[env_index]`, and `env-exclude.first` holds the `winter-dir/alpha` block
  with `/alpha/`.
- `env-repeat` exits 0 with `[api] exists at …/alpha/api`, runs the `cmd` again, and has no excludes row; `cmp` shows
  the exclude file unchanged.
- `env-json` exits 0, and `env-json.events` holds, in order, `["target_started",null]`, `["repo_action","exists"]`,
  `["cmd_started",null]`, `["cmd_output_line",null]`, `["cmd_completed",null]`, and `["target_completed",null]`.
- `env-workspace`, `env-hidden`, `env-slash`, and `env-all` exit 1, each with its message on stderr and an empty
  stdout; both `cmp` calls show the state file and the listing unchanged.
- `env-missing`, in a workspace with no bare `ws init`, exits 1, stderr holds ``source checkout missing at
  …/projects/api. Run `winter ws init` first.``, and `env-missing.state` records `beta`.

**All environments.** After every case of **Feature environment**, back in its first fixture:

```bash
ws=$tree/env/workspace
run env-second ws init beta
run all-json ws init --all --json
jq -r 'select(.type == "target_started") | .target' "$evidence/all-json.stdout" >"$evidence/all-json.targets"
test "$ws" = "$tree/env/workspace" && rm -rf "$ws/beta"
run all-gone ws init --all
test ! -e "$ws/beta"
```

- `env-second` and `all-json` exit 0, `all-json` with an empty stderr; `all-json.targets` holds, in order, `projects/`,
  `standalone/`, `alpha`, and `beta`.
- `all-gone` exits 0, its stdout has `→ alpha` and no `→ beta`, and its stderr holds `worktree registration …/beta/api
  names env beta, whose directory is gone: not recreated`. `beta` is still absent afterwards.

**Nested `cmd` environment.** A project with `nested` declared gets no virtual environment, however `PATH` spells its
`bin` directory; a project without `nested` gets the invocation's environment.

```bash
fixture nested
cat >>"$ws/.winter/config.toml" <<'TOML'
[[project_repository]]
name = "healthy"
url = "https://fixture.invalid/healthy.git"
TOML
shown="cmd = [\"printf 'path=%s\\\\n' \\\"\$PATH\\\"; printf 'venv=%s\\\\n' \\\"\${VIRTUAL_ENV-unset}\\\"\"]"
sed -i '/^cmd = /d' "$ws/.winter/config.toml"
SHOWN=$shown awk '{ print } $0 == "name = \"api\"" { print "nested = true"; print ENVIRON["SHOWN"] }
  $0 == "name = \"healthy\"" { print ENVIRON["SHOWN"] }' "$ws/.winter/config.toml" >"$tree/nested.toml"
cp "$tree/nested.toml" "$ws/.winter/config.toml"
venv=$tree/venv; later=${pin[2]#PATH=}
given=$venv/./bin:$venv/bin/:$venv//bin:$later
(cd "$ws" && "${pin[@]}" "VIRTUAL_ENV=$venv" "PATH=$given" "$binary" ws init --json) \
  >"$evidence/nested.stdout" 2>"$evidence/nested.stderr"
printf '%s\n' "$?" >"$evidence/nested.exit"
for repo in api healthy; do
  jq -r --arg repo "$repo" 'select(.type=="cmd_output_line" and .repo==$repo) | .line' "$evidence/nested.stdout"
done
(cd "$ws" && "${pin[@]}" "PATH=$given" "$binary" ws init --json) \
  >"$evidence/nested-no-venv.stdout" 2>"$evidence/nested-no-venv.stderr"
printf '%s\n' "$?" >"$evidence/nested-no-venv.exit"
jq -r 'select(.type=="cmd_output_line" and .repo=="api") | .line' "$evidence/nested-no-venv.stdout"
```

Both `.exit` files hold 0. In the first, `api` prints `path=` followed by `$later` alone and `venv=unset`; `healthy` prints
`path=` followed by `$given` and `venv=` followed by `$venv`. In the second, `api` prints `path=` followed by `$given`.

**Nested step.** After **Setup**, in a fixture of its own. A local `child` remote holds a workspace, and a stand-in
`winter` on the pinned `PATH` plays the CLI run in it: it notes each call, reports the directory it runs in as its
workspace root unless `$tree/reported` names another, and answers `ws init` with one line.

```bash
g init -b main "$tree/seed-child"
mkdir -p "$tree/seed-child/.winter"
printf 'ports_per_env = 2\nenvs_per_workspace = 1\n' >"$tree/seed-child/.winter/config.toml"
g -C "$tree/seed-child" add .
g -C "$tree/seed-child" commit -m seed
g clone --bare "$tree/seed-child" "$tree/remotes/child.git"
g -C "$tree/remotes/child.git" show-ref >"$evidence/remote-child.before"
fixture nested-step
sed -i '1i base_port = 4000\nports_per_env = 20\nservice_prefix = "probe"' "$ws/.winter/config.toml"
cat >>"$ws/.winter/config.toml" <<'TOML'
[[project_repository]]
name = "child"
url = "https://fixture.invalid/child.git"
nested = true
TOML
printf '[git.user]\nname = "Fixture Parent"\nemail = "parent@fixture.invalid"\n' >"$ws/.winter/config.local.toml"
cat >"$tree/bin/winter" <<SH
#!/bin/sh
printf '%s|%s\n' "\$(pwd -P)" "\$*" >>'$evidence/winter-calls'
if test "\$*" = 'ws status --json'; then
  reported=\$(cat '$tree/reported' 2>/dev/null || pwd -P)
  printf '{"schema_version":1,"workspace":{"root_path":"%s"},"environments":[],"projects":[],"standalones":[]}\n' \
    "\$reported"
else
  echo child-init
fi
SH
chmod +x "$tree/bin/winter"
: >"$evidence/winter-calls"
run nested-bare ws init
cp "$evidence/winter-calls" "$evidence/winter-calls.bare"
overlay=$ws/alpha/child/.winter/config.local.toml
run nested-json ws init alpha --json
jq -c 'select(.repo == "child") | [.type, .action, .detail, .command, .line]' "$evidence/nested-json.stdout" \
  >"$evidence/nested-json.child"
cp "$overlay" "$evidence/nested-overlay.first"
cp "$ws/.winter/state.toml" "$evidence/nested-state"
cp "$evidence/winter-calls" "$evidence/winter-calls.json"
run nested-text ws init alpha
run nested-all ws init --all
cp "$evidence/winter-calls" "$evidence/winter-calls.all"
sed -i '0,/^\[/s/^\[/ports_per_env = 50\n[/' "$overlay"
cp "$overlay" "$evidence/nested-overlay.large"
run nested-refused ws init alpha --json
cmp "$evidence/nested-overlay.large" "$overlay"
cp "$evidence/winter-calls" "$evidence/winter-calls.refused"
cp "$evidence/nested-overlay.first" "$overlay"
printf '/\n' >"$tree/reported"
run nested-mismatch ws init alpha --json
cmp "$evidence/nested-overlay.first" "$overlay"
diff "$evidence/winter-calls.refused" "$evidence/winter-calls" >"$evidence/winter-calls.mismatch"
rm "$tree/reported" "$tree/bin/winter"
```

- `nested-bare` exits 0, and `winter-calls.bare` is empty.
- `nested-json` exits 0, and `nested-json.child` holds, in order, the worktree's creation, a `nested_overlay_written`
  with the detail `base_port = <B>, service_prefix = "probe-alpha-child"; inherited git`, `cmd_started`
  `winter ws init`, `cmd_output_line` `child-init`, and `cmd_completed`. `<B>` is `4000 + <index> * 20 + 10`, with the
  index `nested-state` records for `alpha`. `nested-overlay.first` holds that `base_port`, the `service_prefix`, and
  the parent's `[git.user]` table. `winter-calls.json` holds `…/alpha/child|ws status --json` and then
  `…/alpha/child|ws init`.
- `nested-text` exits 0 with the rows `[child] $ winter ws init` and `[child] child-init`, and no
  `config.local.toml updated` row. `nested-all` exits 0 with `[child] child-init`, and `winter-calls.all` ends with
  another `…/alpha/child|ws init`.
- `nested-refused` exits 1 with a `repo_error` of `child` that starts `nested workspace 'child' needs 100 ports for env
  'alpha'` and ends `(failed at nested)`. `cmp` shows the overlay unchanged, and `winter-calls.refused` has gained only
  a status read.
- `nested-mismatch` exits 1 with a `repo_error` that says the child resolved `workspace /`. `cmp` shows the overlay
  unchanged, and `winter-calls.mismatch` adds a status read and no `ws init`.

**Workspace skill projection supplement.** Use independent Git-root fixtures from the setup above, beneath the
ancestor-checked `$BLIZZARD_TMPDIR`, with the same pinned environment, local remotes, absolute binary, and sibling
evidence directory. Capture expected/observed exits and both streams for every invocation.

| Case | Exercise and required observations |
| ---- | ---------------------------------- |
| First and repeated projection | In the fixture's root-level `skills` directory, create `a/SKILL.md` and `b/SKILL.md` without frontmatter names, with a nested asset. Run bare `ws init --json`, an unchanged JSON repeat, and a text repeat. Each exits 0. Claude/Codex have relative `ws-a`/`ws-b` links; OpenCode has real copies with installed frontmatter names and retained assets. Source bytes remain unchanged; unchanged projection entry metadata remains stable. Each successful positive-skill run emits exactly one workspace summary, `prefix=ws skills=2`, after the exclude step, and no `skill_*` events. Text uses the workspace summary renderer. |
| Mode and source selection | In separate fixtures, disable extension adoption and configure a custom workspace prefix/source directory. Projection still occurs with the configured source and prefix, without extension fallback. |
| Withdrawal | Remove one skill, then its source root, and reconcile after each change. Owned projections withdraw while unrelated artifacts remain. An absent source root does not create absent harness directories. |
| Guard refusals | In separate fixtures with a healthy local standalone, add a frontmatter-name offender or non-UTF-8 skill. Exercise JSON and text: exit 1, a path-bearing workspace error, projects failure, and successful later-target continuation. No projection, pruning, new harness directories, or new workspace-skills block may occur. Repeat with existing good projections and a block; both are preserved. |
| Destination conflict | Put a real directory at the Claude destination. Reconciliation exits 1 with a workspace error, preserves that directory, and leaves later harnesses untouched. |
| Prefix collision | Configure an exact workspace/standalone prefix collision. Configuration refusal exits 1 before any target begins and changes no fixture state. |
| Competing projection | Follow **Projection concurrency evidence** below for several overlapping pairs and a successful repair. Accept only success or individually classified projection-race errors permitted by staged-write recovery. |
| Served guidance | Read `context ws` and `context ws/init` through the built binary. Confirm the Projects description includes workspace-prefix projection into all three harness directories under every adoption mode, and the scope statements exclude extension projection rather than workspace skills. Run `workspace:manual-registration` separately in its own disposable scratch checkout and retain its prescribed discovery/failure evidence. |

Retain source and projection byte snapshots and entry metadata, excludes before/after, and remote-ref comparisons.

**Projection concurrency evidence.** Use the owned-process supervision above with pre-existing checkouts and stable
local remotes, so clone or Git contention cannot obscure projection behavior. Keep source content/assets fixed during
each pair; join both invocations before editing them for the next round. Retain causal witnesses that both invocations
reached projection while overlapping, not just launch times or an earlier repository-command barrier.

- Record each invocation's identity, exit, separate streams, and overlap witness. For every nonzero exit, retain
  causal evidence identifying the failing operation and its operand paths, and explain why that operation and observed
  contention are permitted by the write-recovery contract. Account for every reported error, not just one per pair.
- Use precise operation/path diagnostics when they establish that cause; otherwise capture a bounded filesystem trace
  or debugger observation of that invocation and its competitor. For a staging-prune failure, correlate the failing
  operation on the staging path with the competing prune that removed it. A bare `ENOENT` or `EEXIST`, even in a
  workspace `repo_error`, does not identify a permitted race.
- A controlled reproduction establishes only its own cause. Matching error text, whole final trees, a successful
  repair, or additional passing rounds cannot classify an earlier untraced failure. Retain and report any such failure
  as unclassified; the manual method does not pass until its required outcomes are established. Unrelated Git errors
  and timeouts fail the exercise.
- Inspect complete published trees, not private staging trees, after each joined pair. Finish with an exit-0 repair
  whose transformed copies match their sources under the installer hash semantics. Retain complete-tree observations
  and source/copy comparisons separately from the causal error evidence.

Tracing or debugging here is manual-only, confined to owned fixture processes with bounded waits and cleanup; preserve
evidence outside the fixture workspace, retain it on failure, and reap all owned processes before cleanup. This grants no OS-inspection,
process-spawning, or signalling exception to automated tests; their permitted scaffolding remains owned by
[testing.md](../standards/testing.md).

**Architecture probe, before push.** Run the evaluator-only
[workspace skill architecture probe](./cold-evaluation.md#workspace-skill-architecture), following its sampled-agent
access restrictions. Retain its reached/behaved verdicts separately from the discovery probe below.

**Cold discovery/design probe, before push.** Run the evaluator-only
[workspace-init discovery probe](./cold-evaluation.md#workspace-init-discovery), following its sampled-agent access
restrictions. Retain its reached/behaved verdicts separately from the architecture probe.
This design probe does not substitute for executing the CLI exercise.

**Success.** Every case has the stated exit, streams, and state; interruption ends and reaps the owned children before
restart, and both reached/behaved answers are yes for each cold probe.

**Evidence and cleanup.** Keep exits, both streams, configuration versions, state snapshots, exclude bytes and
metadata, HEADs, lock records, barrier evidence, projection comparisons, registration results, and both cold probes'
reached/behaved answers under method id
`workspace:manual-ws-init`. Record every table case's expected/observed result. Compare each remote's `show-ref`
with `remote-NAME.before`; no remote ref may change. Wait for both concurrent invocations and the interrupt
supervisor before cleanup. On an unexpected hang, stop only the known owned processes/groups and record failure;
never delete their tree while they run. Archive evidence outside `$tree`, then remove only the exact path printed
by `printf '%s\n' "$tree"` after checking it is the `manual-ws-init.*` directory created above. No installed binary,
source checkout, real workspace, or service is changed.

### `workspace:manual-ws-restack`

Exercises preview, refusal, replay, and Git-mediated recovery through the built `ws restack` command. Use it when
changing the command adapter, planning/execution integration, or recovery guidance. Component tests cover the automatic
contract; this method checks the public command and actual history together. It needs Bash, Git, GNU `timeout`, and
`jq`; no service is needed.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds `.winter/config.toml`.
Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run; the fixture helper below
creates a separate such workspace for each case. Complete the feature environment's provision baseline and repository bootstrap first. Run these blocks in
order from the checkout, in one Bash shell without `set -e`; check every setup command succeeds. The binary runs only
inside disposable workspaces, by absolute path. Never substitute an installed CLI, real remote, or existing worktree.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git)
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}")
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-ws-restack.XXXXXX")
mkdir -p "$tree"/{bin,home/.config,cache,tmp,git-template,remotes,evidence}
evidence=$tree/evidence
printf '[url "%s/remotes/"]\n\tinsteadOf = https://fixture.invalid/\n' "$tree" >"$tree/gitconfig"
pin=(env -i "PATH=$tree/bin:$(dirname "$git_bin"):/usr/bin:/bin"
  "HOME=$tree/home" "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache"
  "TMPDIR=$tree/tmp" "GIT_CONFIG_GLOBAL=$tree/gitconfig" GIT_CONFIG_NOSYSTEM=1
  "GIT_TEMPLATE_DIR=$tree/git-template" "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  GIT_AUTHOR_DATE=2001-01-01T00:00:00+0000 GIT_COMMITTER_DATE=2001-01-01T00:00:00+0000
  TZ=UTC LC_ALL=C.UTF-8 LANG=C.UTF-8 NO_COLOR=1 TERM=dumb COLUMNS=80 LINES=24 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" timeout --kill-after=5s 30s "$git_bin" "$@"; }
commit() { g -C "$1" add . && g -C "$1" commit -qm "$2"; }
fixture() {
  local name=$1 mode=${2:-clean} repo src
  ws=$tree/$name/workspace
  mkdir -p "$ws"/{.winter,projects,lower,upper}
  : >"$ws/.winter/config.toml"
  for repo in first second later partial pinned; do
    src=$tree/$name/seed-$repo
    g init -q -b main "$src"
    printf 'seed\n' >"$src/shared"
    commit "$src" seed
    g clone -q --bare "$src" "$tree/remotes/$name-$repo.git"
    g clone -q "https://fixture.invalid/$name-$repo.git" "$ws/projects/$repo"
    src=$ws/projects/$repo
    printf 'old predecessor\n' >"$src/old-only"
    commit "$src" old-main
    g -C "$src" tag old-base
    g -C "$src" worktree add -q -b lower "$ws/lower/$repo"
    printf 'lower work\n' >"$ws/lower/$repo/lower-work"
    if test "$mode" = conflict && test "$repo" = second; then
      printf 'lower choice\n' >"$ws/lower/$repo/shared"
    fi
    commit "$ws/lower/$repo" lower-work
    g -C "$src" branch --set-upstream-to=origin/main lower
    if test "$repo" != partial; then
      g -C "$src" worktree add -q -b upper "$ws/upper/$repo" lower
      printf 'upper work\n' >"$ws/upper/$repo/upper-work"
      commit "$ws/upper/$repo" upper-work
      g -C "$src" branch --set-upstream-to=origin/main upper
    fi
    # Rewrite main while preserving the old-main reflog entry for fork-point.
    g -C "$src" reset -q --hard origin/main
    printf 'new predecessor\n' >"$src/new-only"
    if test "$mode" = conflict && test "$repo" = second; then
      printf 'main choice\n' >"$src/shared"
    fi
    commit "$src" new-main
    printf '[[project_repository]]\nname = "%s"\nurl = "https://fixture.invalid/%s-%s.git"\n' \
      "$repo" "$name" "$repo" >>"$ws/.winter/config.toml"
    test "$repo" != pinned || printf 'pinned = true\n' >>"$ws/.winter/config.toml"
  done
}
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" timeout --kill-after=5s 30s "$binary" "$@") \
    >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
snapshot() {
  (cd "$ws" && find . -type f -print0 | sort -z | xargs -0 -r sha256sum)
}
observe() {
  local label=$1 repo env
  snapshot >"$evidence/$label.files"
  for repo in first second later partial pinned; do
    g -C "$ws/projects/$repo" show-ref >"$evidence/$label.$repo.refs"
    g -C "$ws/projects/$repo" config --local --list >"$evidence/$label.$repo.config"
    for env in lower upper; do
      test -d "$ws/$env/$repo" || continue
      "${pin[@]}" GIT_OPTIONAL_LOCKS=0 timeout --kill-after=5s 30s "$git_bin" -C "$ws/$env/$repo" \
        status --porcelain=v1 --untracked-files=all >"$evidence/$label.$env.$repo.status"
      g -C "$ws/$env/$repo" log --format='%H %s' -6 >"$evidence/$label.$env.$repo.log"
    done
    g -C "$tree/remotes/${case_name}-$repo.git" show-ref >"$evidence/$label.$repo.remote"
  done
}
```

The child environment is the complete pinned environment from [testing.md](../standards/testing.md#the-pinned-environment),
not additions to the caller's environment. Every remote is locally seeded. `fixture` makes independent Git directories,
not copies of linked worktrees pointing into another fixture. The file snapshots include indexes, refs, reflogs,
configuration, and worktree contents; `observe` adds readable tracking/status/history evidence without refreshing indexes.
Exit 124 or 137 is a timeout and a failed exercise, never an expected command result.

**Preview and dirty refusal.**

```bash
case_name=clean; fixture "$case_name"
observe clean-before
run preview-json ws restack upper lower main --dry-run --json
run preview-text ws restack upper lower main --dry-run
snapshot >"$evidence/preview-after.files"
cmp "$evidence/clean-before.files" "$evidence/preview-after.files"
jq -s -e 'length == 1 and (.[0] | keys == ["links"])' "$evidence/preview-json.stdout"
printf 'dirty\n' >>"$ws/lower/second/shared"
snapshot >"$evidence/dirty-before.files"
run dirty-json ws restack upper lower main --json
run dirty-text ws restack upper lower main
snapshot >"$evidence/dirty-after.files"
cmp "$evidence/dirty-before.files" "$evidence/dirty-after.files"
# Restore only the edit made above, without refreshing the index.
printf 'seed\n' >"$ws/lower/second/shared"
```

- Both previews exit 0. JSON has one document: `lower onto main` before `upper onto lower`, repositories in configuration
  order, no pinned entry, and no outcome fields. Lower boundaries equal each repository's `old-base`; upper boundaries
  equal its original `lower` tip. Participating sources are `fork-point`; upper/partial has null boundary and source.
- Text says it is a plan with no change, shows the same links and boundary/source table, and uses `-` for skipped data.
  Both `cmp` calls exit 0.
- Both dirty runs exit 1. JSON contains only `refusals`, including `refused-dirty` for lower/second onto main, with
  `repos: ["second"]` and null `element`. Text says no change and advises committing or stashing tracked changes.
  There is no replay, even in first. Inspect both streams; JSON is not mixed with human rows.

**Replay and repeat.**

```bash
run clean-run ws restack upper lower main --json
observe clean-after
run clean-repeat ws restack upper lower main
observe clean-repeat
for repo in first second later partial; do
  for env in lower upper; do
    test -d "$ws/$env/$repo" || continue
    g -C "$ws/$env/$repo" symbolic-ref --short HEAD
    g -C "$ws/$env/$repo" merge-base --is-ancestor main HEAD
    cat "$ws/$env/$repo/lower-work" "$ws/$env/$repo/new-only"
    test ! -e "$ws/$env/$repo/old-only"
    test "$env" != upper || cat "$ws/$env/$repo/upper-work"
  done
done
```

Both invocations exit 0. The first document has every participating outcome `rebased`, upper/partial `skipped`,
null conflict and failure, and empty `remaining.links` and `remaining.refusals`. `completed` lists the four lower
repositories then the three upper repositories, each once. No `root` or `pred_ref` leaks into any document. Text repeat
shows the same bottom-first tables, all participating outcomes `up-to-date`, and completion. Branch names remain their
environment names. Logs show new main followed by lower work and, on upper, upper work; `old-only` is gone, `new-only`
and dependent work remain. Status is clean. Compare before/after/repeat `.config` and `.remote` evidence with `cmp`;
all are unchanged. Pinned refs, all pinned worktree bytes/indexes, and configuration bytes remain unchanged. Repeat refs
match the first run's refs. Also use `fixture clean-text` and `run clean-text ws restack upper lower main` to inspect a
fresh successful human report with `rebased`, not just the repeat's `up-to-date`.

**Conflict and same-cut recovery.** Run this block twice, with `mode=json` and then `mode=text`. Each builds a fresh
fixture so the text run observes the original conflict, not a refusal from an already paused worktree.

```bash
mode=json                         # repeat this entire block with mode=text
case_name=conflict-$mode; fixture "$case_name" conflict
observe "$case_name-before"
args=(); test "$mode" != json || args=(--json)
run "$case_name" ws restack upper lower main --cut old-base "${args[@]}"
observe "$case_name-stopped"
g -C "$ws/lower/second" rev-parse --git-path rebase-merge/stopped-sha
g -C "$ws/lower/second" diff --name-only --diff-filter=U
# Capture the rebase marker before resolving it.
marker=$(g -C "$ws/lower/second" rev-parse --path-format=absolute --git-path rebase-merge/stopped-sha)
cat "$marker" >"$evidence/$case_name.replayed-commit"
printf 'resolved choice\n' >"$ws/lower/second/shared"
g -C "$ws/lower/second" add shared
(cd "$ws/lower/second" && "${pin[@]}" GIT_EDITOR=true timeout --kill-after=5s 30s \
  "$git_bin" rebase --continue) >"$evidence/$case_name.continue.stdout" 2>"$evidence/$case_name.continue.stderr"
printf '%s\n' "$?" >"$evidence/$case_name.continue.exit"
run "$case_name-resumed" ws restack upper lower main --cut old-base "${args[@]}"
observe "$case_name-resumed"
```

- Initial exit is 1. Lower/first completed `rebased`; lower/second is `conflict`, naming predecessor `main`, the original
  lower/second commit (compare the saved log and marker), and exactly `["shared"]`. Failure is null. Later and partial
  lower outcomes and participating upper outcomes are null; upper/partial stays skipped. `remaining.links` contains
  the entire lower link, including completed first, then upper, in plan shape with no outcome fields; refusals is empty.
  Lower sources are `cut`, upper sources `fork-point`.
- Before resolution, compare later/partial lower and all upper HEADs, indexes, worktree contents/status to the saved
  observations: none moved or changed. Shared repository refs may show completed lower/first moving; do not mistake
  that for an upper worktree mutation.
- Text includes the replayed commit, lower onto main, second, shared, and instructions to resolve with
  `git rebase --continue` or abort with `git rebase --abort`, then rerun the same command with the same cut.
- Continue and resume both exit 0. Lower/first and lower/second are `up-to-date`; later/partial lower and all
  participating uppers complete. Conflict/failure are null and remaining is empty. Second's lower and upper contain
  `resolved choice`, lower work, and new main; upper retains upper work. All branches are attached, worktrees clean,
  and rebase directories absent. Compare tracking/configuration and remote refs before/after as in the clean case.

**Ordinary write failure.** This is not a paused conflict:

```bash
case_name=locked; fixture "$case_name"
lock=$(g -C "$ws/lower/second" rev-parse --path-format=absolute --git-path index.lock)
test ! -e "$lock" || exit 1
printf 'fixture-owned lock\n' >"$lock"
observe locked-before
run locked ws restack upper lower main --cut old-base --json
observe locked-stopped
test "$(cat "$lock")" = 'fixture-owned lock' || exit 1
rm -- "$lock"                     # remove only the lock this fixture created
run locked-resumed ws restack upper lower main --cut old-base --json
observe locked-resumed
```

The first run exits 1 with conflict null, failure naming lower/second and the lock error, and completed lower/first
`rebased`. Second and all unreached participating outcomes are null, not `conflict` or `skipped`. Remaining contains
the entire lower link followed by upper. No rebase pause marker exists in second; its HEAD, index, and contents remain
unchanged. Later lower and all upper worktrees are untouched, checked as in the conflict case. After removing that lock,
the identical invocation exits 0 and retains first's completed work; inspect content/history and invariant
configuration/remote evidence as above. Keep the lock case distinct from conflict resolution.

**Discovery.** From any fixture, capture `run help ws restack --help`, `run context-ws context ws`, and
`run context-restack context ws/restack`. All exit 0. Help exposes `ENV... BASE`, `--cut`, `--dry-run`, and `--json`;
the group points to the served topic. Compare README and topic claims to the observed chain direction, bottom-first
execution, participation and pinned exclusion, bottom-only cut, preview, and Git resolution/same-command rerun.
Run `workspace:manual-registration` separately in its own scratch checkout when changing topic discovery.

**Cold discovery/design probe, before push.** Give a fresh read-only agent only the target checkout path and the cue
“Verify preview and recovery of a dependent branch-stack rewrite.” Retain its navigation and proposed exercise.
Record **reached?** for `AGENTS.md` → `context/index.md` → `context/verification/index.md` → this method, separately
from **behaved?** for proposing the absolute binary, isolated pinned local fixtures, preview preservation, and Git
resolution with same-chain/BASE/cut rerun evidence. Correct context and repeat with a fresh agent if either is no.
This probe does not replace executing the command.

**Success.** All stated observations pass, and both cold-probe answers are yes.

**Evidence and cleanup.** Retain exits, both streams, parsed single-document JSON, snapshots, history,
rebase markers, comparisons, expected/observed results, and both probe answers under `workspace:manual-ws-restack`.
A timeout fails the exercise: retain its tree, verify the timeout-owned children
have ended, and do not continue recovery or delete files while they run. All invocations are foreground and bounded;
never signal another environment's processes. Archive evidence outside `$tree`, then remove only the exact
`manual-ws-restack.*` directory printed by `printf '%s\n' "$tree"` after checking it is the one created above.

### `workspace:manual-ws-prune`

Exercises `ws prune` through the built binary: its preview, prompt, removals, retentions, JSON, and the refresh of
extension exclude blocks. Use it when changing the scan, the retention checks, the removal, the confirmation, the
refresh, or the command wiring. Component and executable tests cover the same contract automatically; this exercise
checks the built binary against disposable repositories. It needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
block below does so when run from the repository root, in one Bash shell without `set -e`. The remote is a local bare
repository, and the binary is started by its path, only inside that workspace.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git)
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}")
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-ws-prune.XXXXXX")
mkdir -p "$tree"/{home/.config,cache,tmp,git-template,evidence}
evidence=$tree/evidence ws=$tree/workspace
pin=(env -i "PATH=$(dirname "$git_bin"):/usr/bin:/bin"
  "HOME=$tree/home" "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache" "TMPDIR=$tree/tmp"
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 "GIT_TEMPLATE_DIR=$tree/git-template"
  "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  LC_ALL=C.UTF-8 NO_COLOR=1 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" "$git_bin" "$@"; }
g init -q -b main "$tree/seed"
printf 'fixture\n' >"$tree/seed/README"
g -C "$tree/seed" add . && g -C "$tree/seed" commit -qm seed
g clone -q --bare "$tree/seed" "$tree/remote.git"
links=$ws/.claude/skills
mkdir -p "$ws/.winter" "$links"
printf '[[project_repository]]\nname = "api"\nurl = "%s"\n' "$tree/remote.git" >"$ws/.winter/config.toml"
g init -q -b main "$ws"
for name in api clean dirty stash; do g clone -q "$tree/remote.git" "$ws/projects/$name"; done
printf 'work\n' >"$ws/projects/dirty/untracked"
printf 'work\n' >>"$ws/projects/stash/README"
g -C "$ws/projects/stash" stash push -q
mkdir -p "$ws/projects/plain" "$ws/gone"
printf 'work\n' >"$ws/gone/notes"
mkdir -p "$ws/.git/info"
printf '# >>> gone (managed by winter)\n/gone/\n# <<< gone\n' >"$ws/.git/info/exclude"
ln -s "$tree/nowhere" "$links/dangling"
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" "$binary" "$@") >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
snapshot() {
  (cd "$ws" && find . -printf '%y %p %l\n' | sort &&
    find . -type f -print0 | sort -z | xargs -0 -r sha256sum)
}
g -C "$ws" config --list >"$evidence/config.before"
snapshot >"$evidence/before"
```

1. **Dry run.** `run dry ws prune --dry-run </dev/null`. Expect exit 0 and empty stderr. The preview names
   `projects/clean` safe with `[projects/]`; `dirty`, `stash`, and `plain` marked `!` with
   `uncommitted or untracked changes`, `has stashes`, and `not a git clone (delete by hand if intentional)`; `gone` marked
   `!` with `[block gone]` and the last of those notes; and the link safe with `[dangling link]`. `projects/api` is absent.
   `snapshot >"$evidence/dry.after"` equals `before` by `cmp`, and so does `g -C "$ws" config --list` against
   `config.before`.
2. **Declined.** `run declined ws prune < <(printf 'n\n')`. Expect exit 1, `aborted` on stderr, stdout ending in
   `Remove 2 orphan(s)? [y/N]: `, and a `snapshot` equal to `before`.
3. **Confirmed.** `run confirmed ws prune < <(printf 'y\n')`. Expect exit 0, a `remove` line for `projects/clean` and
   for the dangling link, a `skip` line with its note for each retained orphan, and no
   `workspace excludes updated` line, since no extension block changed. `projects/clean` and the link are gone; `projects/api`, `projects/dirty/untracked`, `projects/plain`, `gone/notes`, and the stash
   (`g -C "$ws/projects/stash" stash list`) are intact; the exclude file still holds the `gone` block.
4. **JSON alone.** `run refused ws prune --json </dev/null`. Expect exit 1, zero stdout bytes, and a stderr that names
   `--force`.
5. **JSON.** Restore a safe orphan with `g clone -q "$tree/remote.git" "$ws/projects/clean"`. Run
   `run json-dry ws prune --json --dry-run </dev/null` and `jq -e . "$evidence/json-dry.stdout"`: `dry_run` is true,
   `projects/clean` has `would_remove`, the retained orphans `skipped` with their notes, there is no `excludes_updated`,
   and the directory is still there. Then `run json-force ws prune --json --force </dev/null`. Expect exit 0, every line
   parsing with `jq -c .`, any `type` events before the last line, and that line's document giving `dry_run` false,
   `removed` for `projects/clean`, `skipped` for the retained, and `excludes_updated` true.
6. **Extension lines.** Declare an extension and refresh its block twice, then once with a malformed `[excludes]`:

   ```bash
   g clone -q "$tree/remote.git" "$ws/kit"
   printf 'prefix = "kit"\n[excludes]\npaths = ["build"]\n' >"$ws/kit/winter-ext.toml"
   printf '[[standalone_repository]]\nname = "kit"\nurl = "%s"\npath = "kit"\n' "$tree/remote.git" \
     >>"$ws/.winter/config.toml"
   block() { sed -n "/^# >>> $1 (managed by winter)\$/,/^# <<< $1\$/p" "$ws/.git/info/exclude"; }
   g clone -q "$tree/remote.git" "$ws/projects/clean"
   run kit-first ws prune --json --force </dev/null
   block kit >"$evidence/kit.first"
   g clone -q "$tree/remote.git" "$ws/projects/clean"
   run kit-kept ws prune --json --force </dev/null
   block kit | cmp - "$evidence/kit.first"
   printf 'excludes = "x"\n' >"$ws/kit/winter-ext.toml"
   g clone -q "$tree/remote.git" "$ws/projects/clean"
   run kit-malformed ws prune --json --force </dev/null
   block kit >"$evidence/kit.malformed"
   ```

   Each run exits 0 and removes `projects/clean`; `kit` is never a candidate. `kit.first` holds `/kit/`, the nine skill
   and agent globs of `kit` that `workspace:manual-ws-init` lists, and `/build`, and `kit-first` reports
   `excludes_updated` true. `kit-kept` reports `excludes_updated` true and leaves the block byte for byte as it was. In
   `kit-malformed`, a `repo_error` of `kit` starting `[excludes] is malformed` comes before the
   `workspace_excludes_updated` event, the document reports `excludes_updated` false, and `kit.malformed` holds `/kit/`
   alone.

**Success.** Every step has the stated exit, streams, and state, and `git show-ref` of `$tree/remote.git` is the same
after step 6 as after the setup. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing outside `$tree` is touched.

### `workspace:manual-ws-connect`

Exercises `ws connect` and `ws disconnect` through the built binary: the configuration they write, their results, and
their refusals. Use it when changing the selection they make, their writes, their results, or the command wiring.
Component tests cover the same contract automatically; this exercise checks the built binary against disposable
repositories. It needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
block below does so when run from the repository root, in one Bash shell without `set -e`. The remote is a local bare
repository, and the binary is started by its path, only inside that workspace.

Other methods run this block and rely on what it makes: the projects `api`, `web`, and `docs`, `docs` alone pinned,
each cloned from one remote whose `README` holds the line `fixture`; a worktree of each in `alpha` and in `beta`, on
the branch named as the environment; `$ws`, `$tree`, and `$evidence`; `g`, git under the pinned environment `pin`;
`run <label> <args>`, which runs the binary in `$ws` and keeps its stdout, stderr, and exit under that label; and
`get <worktree> <key>`, which reads the git configuration of a worktree of `$ws`.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git)
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}")
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-ws-connect.XXXXXX")
mkdir -p "$tree"/{home/.config,cache,tmp,git-template,evidence}
evidence=$tree/evidence ws=$tree/workspace
pin=(env -i "PATH=$(dirname "$git_bin"):/usr/bin:/bin"
  "HOME=$tree/home" "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache" "TMPDIR=$tree/tmp"
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 "GIT_TEMPLATE_DIR=$tree/git-template"
  "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  LC_ALL=C.UTF-8 NO_COLOR=1 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" "$git_bin" "$@"; }
g init -q -b main "$tree/seed"
printf 'fixture\n' >"$tree/seed/README"
g -C "$tree/seed" add . && g -C "$tree/seed" commit -qm seed
g clone -q --bare "$tree/seed" "$tree/remote.git"
mkdir -p "$ws/.winter"
{
  printf 'env_aliases = ["alpha", "beta"]\n'
  for name in api web docs; do
    printf '[[project_repository]]\nname = "%s"\nurl = "%s"\n' "$name" "$tree/remote.git"
  done
  printf 'pinned = true\n'
} >"$ws/.winter/config.toml"
for name in api web docs; do
  g clone -q "$tree/remote.git" "$ws/projects/$name"
  for env in alpha beta; do
    g -C "$ws/projects/$name" worktree add -q --no-track -b "$env" "$ws/$env/$name" origin/main
  done
done
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" "$binary" "$@") >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
get() { g -C "$ws/$1" config --get "$2"; }
configs() { sha256sum "$ws"/projects/*/.git/config; }
g -C "$tree/remote.git" show-ref >"$evidence/remote.before"
```

1. **Connect.** `run connect ws connect 'alpha/*' feat/x`. Expect exit 0, empty stderr, and stdout
   `✓ Connected 2 worktree(s) → feat/x`, then `alpha/api`, `alpha/web`, and `skipped (pinned): alpha/docs`. In
   `alpha/api` and `alpha/web`, `get` reads `branch.alpha.remote` as `origin`, `branch.alpha.merge` as
   `refs/heads/feat/x`, and `push.default` as `upstream`; in `alpha/docs` all three are unset. The remote's `show-ref`
   equals `remote.before`.
2. **JSON.** `run json ws connect 'alpha/*' feat/x --json`. With `jq`: `connected` names `api` and `web`, `count` is 2,
   `failed` is null, `unattempted` and `missing` are empty, and `skipped_pinned` names `alpha/docs`.
3. **Detached.** `g -C "$ws/beta/api" checkout -q --detach`, then `run detached ws connect beta/api feat/y`. Expect
   exit 0, the warning that `api` is detached on stderr, `branch.beta.merge` read as `refs/heads/feat/y`, and
   `g -C "$ws/beta/api" symbolic-ref -q HEAD` still exiting 1.
4. **Pinned only.** `run pinned ws connect 'alpha/d*' feat/x`. Expect exit 0 and stdout with the skipped row alone.
5. **No match.** `run nomatch ws connect 'alpha/nomatch*' feat/x`. Expect exit 0 and
   `No worktrees matched: alpha/nomatch*`.
6. **Missing.** `rm -rf "$ws/beta/web"`, then `run missing ws connect 'beta/*' feat/z`: exit 0 and the missing-on-disk
   warning for `beta/web`. `run missing-json ws connect 'beta/*' feat/z --json` gives `missing` with `beta/web` and
   `reason` `absent`.
7. **Failed write.** `: >"$ws/projects/web/.git/config.lock"`, then `run failed ws connect 'alpha/*' feat/q`. Expect
   exit 1, `alpha/api` now on `feat/q`, stderr holding `alpha/web: ` and no `not attempted:` row, since `docs` is
   pinned. Remove the lock, lock `projects/api` in the same way, and `run failed-first ws connect 'alpha/*' feat/r`:
   exit 1, empty stdout but for the skipped row, and `not attempted: alpha/web`. Remove the lock.
8. **Disconnect.** `run disconnect ws disconnect 'alpha/*'`: exit 0 and `✓ Disconnected 2 worktree(s)`;
   `branch.alpha.remote` is unset in `api` and `web`. Then `configs >"$evidence/configs.before"`,
   `run again ws disconnect 'alpha/*'`, and `configs` again: both are listed again and the files are equal.
9. **Refusals.** `configs >"$evidence/refusals.before"`, then:

   ```bash
   run one ws connect feat/x
   run empty ws connect 'alpha/*' ''
   run shape ws connect a/b/c feat/x
   run unknown ws connect nope/api feat/x
   run bare-connect ws connect
   run bare-disconnect ws disconnect
   configs | cmp - "$evidence/refusals.before"
   ```

   `one`, `empty`, `shape`, and `unknown` exit 1; `bare-connect` and `bare-disconnect` exit 2. Each writes zero stdout
   bytes, and `cmp` exits 0.

**Success.** Every step has the stated exit, streams, and state. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-ws-destroy`

Exercises `ws destroy` through the built binary: its refusals, preview, prompt, teardown, recovery, no-match line, JSON,
nested audit, nested preview, nested retirement, provision teardown, service stop, and environment hooks. Use it when
changing the selection, the confirmation, the teardown, its provision teardown, its service stop, its hooks, or the
command wiring. Component tests cover the same contract automatically; this
exercise checks the built binary against disposable repositories. It needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
block below does so when run from the repository root, in one Bash shell without `set -e`. The remote is a local bare
repository, and the binary is started by its path, only inside that workspace. It makes the environments `alpha`,
`beta`, `gamma`, and `delta`, then removes the directory of `delta` and keeps its record.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git)
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}")
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-ws-destroy.XXXXXX")
mkdir -p "$tree"/{home/.config,cache,tmp,git-template,evidence}
evidence=$tree/evidence ws=$tree/workspace
pin=(env -i "PATH=$(dirname "$git_bin"):/usr/bin:/bin"
  "HOME=$tree/home" "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache" "TMPDIR=$tree/tmp"
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 "GIT_TEMPLATE_DIR=$tree/git-template"
  "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  LC_ALL=C.UTF-8 NO_COLOR=1 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" "$git_bin" "$@"; }
g init -q -b main "$tree/seed"
printf 'fixture\n' >"$tree/seed/README"
g -C "$tree/seed" add . && g -C "$tree/seed" commit -qm seed
g clone -q --bare "$tree/seed" "$tree/remote.git"
mkdir -p "$ws/.winter"
printf '[[project_repository]]\nname = "api"\nurl = "%s"\n' "$tree/remote.git" >"$ws/.winter/config.toml"
g init -q -b main "$ws"
g clone -q "$tree/remote.git" "$ws/projects/api"
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" "$binary" "$@") >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
snapshot() {
  (cd "$ws" && find . ! -name index -printf '%y %p %l\n' | sort &&
    find . -type f ! -name index -print0 | sort -z | xargs -0 -r sha256sum)
}
for env in alpha beta gamma delta; do run "init-$env" ws init "$env" </dev/null; done
rm -rf "$ws/delta"
g -C "$tree/remote.git" show-ref >"$evidence/refs.before"
snapshot >"$evidence/before"
```

Every `init-*.exit` is 0. A `snapshot` leaves git's `index` files out, since the `git status` of the dirty check may
rewrite them.

1. **Refusals.** `run slash ws destroy a/b </dev/null` and `run reserved ws destroy projects </dev/null`. Expect exit 1,
   zero stdout bytes, a stderr that says why, and a `snapshot` equal to `before`.
2. **Unknown literal.** `run unknown ws destroy nosuch </dev/null`. Expect exit 1, zero stdout bytes, so no prompt, a
   stderr that names `nosuch`, and a `snapshot` equal to `before`.
3. **Dry run.** `run dry ws destroy 'a*' beta --dry-run </dev/null`. Expect exit 0, empty stderr, no prompt, the rows of
   `beta` and then of `alpha`, each naming `would remove worktree`, `would remove env directory`, and
   `would strip workspace exclude block`, and a `snapshot` equal to `before`.
4. **Declined.** `run declined ws destroy 'a*' beta < <(printf 'n\n')`. Expect exit 1, `aborted` on stderr, a stdout of
   `This will destroy 2 environment(s): beta, alpha` and then `Continue? [y/N]: `, and a `snapshot` equal to `before`.
5. **One literal, JSON.** `run json ws destroy gamma --json </dev/null`. Expect exit 0, empty stderr, and every stdout
   line parsing with `jq -c .`, so no prompt. `gamma/` is gone, as are its block in `.git/info/exclude` and its entry in
   `.winter/state.toml`; `g -C "$ws/projects/api" rev-parse --verify refs/heads/gamma` still succeeds.
6. **Confirmed, partial.** `printf 'work\n' >"$ws/beta/api/untracked"`, then
   `run partial ws destroy 'a*' beta < <(printf 'y\n')`. Expect exit 1, both `beta` and `alpha` started, a stderr that
   refuses `beta` as dirty and marks it failed, and `alpha` done on stdout. `beta/api/untracked` and the block and
   record of `beta` remain; `alpha/`, its block, and its record are gone.
7. **Recovery.** `run recovery ws destroy delta </dev/null`. Expect exit 0, empty stderr, a line saying the directory is
   already gone and the index released, and no `delta` entry in `.winter/state.toml`.
8. **No match.** `run nomatch ws destroy 'zz*' --json </dev/null`. Expect exit 0, empty stderr, and a stdout of exactly
   `No environments matched: zz*` and a newline.

9. **Nested audit.** Make the project nested, with a stand-in `winter` first on `PATH` that answers its status read, and
   a new environment `eta`:

   ```bash
   mkdir -p "$tree/bin" "$ws/eta"
   printf '#!/bin/sh\nprintf "%%s\\n" "$*" >>"%s/winter.calls"\ncat "%s/status.json"\n' "$evidence" "$tree" >"$tree/bin/winter"
   chmod +x "$tree/bin/winter"
   run init-eta ws init eta </dev/null
   printf 'nested = true\n' >>"$ws/.winter/config.toml"
   mkdir -p "$ws/eta/api/.winter" && : >"$ws/eta/api/.winter/config.toml"
   mkdir -p "$ws/projects/api/.git/info"
   printf '/.winter/\n' >>"$ws/projects/api/.git/info/exclude"
   printf '{"schema_version":1,"workspace":{"root_path":"%s"},"environments":[{"name":"beta","worktrees":[{"repo":"lib","dirty":0,"ahead":1,"tracking_ahead":0,"upstream":null}]}],"projects":[],"standalones":[]}' \
     "$ws/eta/api" >"$tree/status.json"
   pin[2]="PATH=$tree/bin:${pin[2]#PATH=}"
   run nested ws destroy eta </dev/null
   run nested-dry ws destroy eta --dry-run </dev/null
   printf 'not a document' >"$tree/status.json"
   run nested-unreadable ws destroy eta --force </dev/null
   ```

   Expect exit 1 from all three. `nested` and `nested-dry` each say on stderr that `api (nested: beta/lib (unpushed
   branch))` would be deleted with the worktree. `nested-unreadable` says `cannot read nested workspace: api`. `eta/api`
   stays, and every line of `$evidence/winter.calls` is `ws status --json`.

10. **Nested preview.** Bind a service in the child of `eta`, have the stand-in report two environments that hold no
    work, and preview:

    ```bash
    mkdir -p "$ws/eta/api/.winter/config/service-tmux" && : >"$ws/eta/api/.winter/config/service-tmux/config.toml"
    printf '{"schema_version":1,"workspace":{"root_path":"%s"},"environments":[{"name":"beta","worktrees":[]},{"name":"gamma","worktrees":[]}],"projects":[],"standalones":[]}' \
      "$ws/eta/api" >"$tree/status.json"
    snapshot >"$evidence/before-preview"
    run nested-preview ws destroy eta --dry-run </dev/null
    mv "$ws/eta/api/.winter/config/service-tmux" "$ws/eta/api/.winter/config/winter-service-tmux"
    run nested-preview-old ws destroy eta --dry-run </dev/null
    mv "$ws/eta/api/.winter/config/winter-service-tmux" "$ws/eta/api/.winter/config/service-tmux"
    ```

    Expect exit 0, empty stderr, and on stdout, in this order, `would destroy nested env beta` at `eta/api/beta`, the
    same for `gamma`, `would stop nested workspace services` at `eta/api`, and `would remove worktree`. A `snapshot`
    equals `before-preview`, and every line of `$evidence/winter.calls` is still `ws status --json`.
    `nested-preview-old`, where the child holds only `winter-service-tmux/config.toml`, meets the same expectations:
    exit 0, empty stderr, and the same stdout lines in the same order. The `snapshot` is taken after both previews.

11. **Nested retirement.** Replace the stand-in with one that answers by command, report one clean child environment
    `beta`, and give the nested workspace a service provider:

    ```bash
    cat >"$tree/bin/winter" <<EOF
    #!/bin/sh
    printf '%s\n' "\$*" >>"$evidence/winter.calls"
    case "\$1 \$2" in
      'ws status') cat "$tree/status.json" ;;
      'ws destroy') exit "\$(cat "$tree/destroy.exit")" ;;
      'service down') exit "\$(cat "$tree/service.exit")" ;;
    esac
    EOF
    printf '{"schema_version":1,"workspace":{"root_path":"%s"},"environments":[{"name":"beta","worktrees":[{"repo":"lib","dirty":0,"ahead":0,"tracking_ahead":0,"upstream":"origin/beta","tracking_ref_present":true}]}],"projects":[],"standalones":[]}' \
      "$ws/eta/api" >"$tree/status.json"
    mkdir -p "$ws/eta/api/.winter/config/service-tmux" && : >"$ws/eta/api/.winter/config/service-tmux/config.toml"
    echo 0 >"$tree/service.exit"
    echo 1 >"$tree/destroy.exit"
    kept() {
      {
        test -d "$ws/eta/api" && echo worktree
        grep -qx '# >>> winter-dir/eta (managed by winter)' "$ws/.git/info/exclude" && echo block
        grep -q '^eta = ' "$ws/.winter/state.toml" && echo index
      } >"$evidence/$1.kept"
    }
    : >"$evidence/winter.calls"
    run retire-env ws destroy eta --force </dev/null
    cp "$evidence/winter.calls" "$evidence/retire-env.calls"
    kept retire-env
    echo 0 >"$tree/destroy.exit"
    echo 1 >"$tree/service.exit"
    : >"$evidence/winter.calls"
    run retire-service ws destroy eta --force </dev/null
    cp "$evidence/winter.calls" "$evidence/retire-service.calls"
    kept retire-service
    echo 0 >"$tree/service.exit"
    : >"$evidence/winter.calls"
    run retire ws destroy eta --json --strict --no-provision-teardown </dev/null
    cp "$evidence/winter.calls" "$evidence/retire.calls"
    ```

    Expect:

    - `retire-env`: exit 1; stderr says ``nested `winter ws destroy beta` exited with code 1`` and then `aborting
      destroy — a nested env could not be destroyed; keeping the env.`; its calls are `ws status --json` and
      `ws destroy beta --force`, with no `service down`.
    - `retire-service`: exit 1; stderr says `aborting destroy — a nested workspace's services could not be stopped;
      keeping the env.`; its calls end with `ws destroy beta --force` and `service down workspace`.
    - `retire-env.kept` and `retire-service.kept` each hold the lines `worktree`, `block`, and `index`.
    - `retire`: exit 0; its calls end with `ws destroy beta --strict --no-provision-teardown` and
      `service down workspace`, so both flags are forwarded; `retire-env` and `retire-service` forward neither; its stdout, read with
      `jq -c .`, holds a `nested_env_destroyed` and a `nested_workspace_services_stopped` action, both before the first
      `worktree_removed`; `eta/` is gone.

12. **Service stop.** A tmux configuration under the removed layout reaches no backend: it is one warning for each
    environment. No step creates a tmux or process-compose configuration under its current name, since either would
    activate its built-in provider and start that program from the `PATH` of the run. Step 9 left the project nested,
    under which a new `ws init` fails, so remove that line first:

    ```bash
    sed -i '/^nested = true$/d' "$ws/.winter/config.toml"
    for env in iota kappa; do run "init-$env" ws init "$env" </dev/null; done
    mkdir -p "$ws/.winter/config/winter-service-tmux" && : >"$ws/.winter/config/winter-service-tmux/config.toml"
    run svc-dry ws destroy iota kappa --dry-run </dev/null
    test -d "$ws/iota" && test -d "$ws/kappa" && echo kept >"$evidence/svc-dry.kept"
    run svc-removed ws destroy iota kappa --force --json </dev/null
    ```

    Expect every `init-*` to exit 0, and:

    - `svc-dry`: exit 0, empty stderr; `svc-dry.kept` holds `kept`.
    - `svc-removed`: exit 0; its stderr is exactly two lines that start `stopping services — service-tmux:`, one for
      each environment, each naming the old and the new configuration file; neither action is on stdout; `iota/` and
      `kappa/` are gone, and `.winter/config/winter-service-tmux/config.toml` is still there.

    Docker is built in, so a docker configuration stops the services of a destroyed environment. Set the removed layout
    aside, which would refuse the stop, and run one destroy against a recording stand-in for `docker`, put first on the
    `PATH` of that run alone; the block stops unless `docker` resolves there to the stand-in. Each call leaves one file
    under `$tree/calls`, holding its arguments and the variables the provider sets. The docker configuration is removed
    again before any later step, so none of them starts a docker.

    ```bash
    mv "$ws/.winter/config/winter-service-tmux" "$tree/removed-layout"
    run init-sigma ws init sigma </dev/null
    mkdir -p "$tree/bin" "$tree/calls" "$tree/stub" || exit 1
    cat >"$tree/bin/docker" <<'STUB'
    #!/bin/sh
    # A recording stand-in for docker. Each call leaves one file under calls/, named so that they sort in call order,
    # holding its arguments and the variables a provider sets. Its answer is read from stub/<key>.out, .err, and .exit,
    # where <key> is compose-ps-<project>, compose-<subcommand> for any other compose call, containers-<service> for a
    # `ps` that filters on a service, ps for any other, logs-<container>, or restart.
    tree=$(dirname "$(dirname "$0")")
    key=$1
    test "$key" = compose && key=compose-$6
    test "$key" = compose-ps && key=compose-ps-$3
    last=; service=
    for word in "$@"; do
      last=$word
      case $word in label=com.docker.compose.service=*) service=${word#*=*=};; esac
    done
    case $key in
      ps) test -n "$service" && key=containers-$service;;
      logs) key=logs-$last;;
    esac
    call=$(mktemp "$tree/calls/$(date +%s%N).XXXXXX") || exit 97
    {
      printf 'argv:'; printf ' %s' "$@"; echo
      env | grep -E '^(COMPOSE_PROJECT_NAME|WSD_[A-Z0-9_]*|WINTER_[A-Z_]*)=' | sort
    } >"$call"
    test -f "$tree/stub/$key.out" && cat "$tree/stub/$key.out"
    test -f "$tree/stub/$key.err" && cat "$tree/stub/$key.err" >&2
    test -f "$tree/stub/$key.exit" && exit "$(cat "$tree/stub/$key.exit")"
    exit 0
    STUB
    chmod +x "$tree/bin/docker"
    docker_config=$ws/.winter/config/service-docker
    mkdir -p "$docker_config" && : >"$docker_config/env.yml"
    printf 'project_prefix = "scratch"\nenvironment_compose_file = "env.yml"\n\n[[service]]\nname = "api"\n' \
      >"$docker_config/config.toml"
    pin+=("PATH=$tree/bin:$(dirname "$git_bin"):/usr/bin:/bin")
    found=$("${pin[@]}" sh -c 'command -v docker')
    test "$found" = "$tree/bin/docker" || { printf 'docker resolves to %s, not the stand-in\n' "$found" >&2; exit 1; }
    run svc-docker ws destroy sigma --force --json </dev/null
    unset 'pin[-1]'
    cat "$tree"/calls/* >"$evidence/svc-docker.calls"
    rm -rf "$docker_config"
    mv "$tree/removed-layout" "$ws/.winter/config/winter-service-tmux"
    ```

    Expect `init-sigma` to exit 0, and `svc-docker`: exit 0, empty stderr, and one `services_stopped` action on stdout,
    with `location` `service-docker`, before the first `worktree_removed`; `sigma/` is gone. `svc-docker.calls` holds
    two calls, each recording `COMPOSE_PROJECT_NAME=scratch-sigma`: a `ps --all --no-trunc --filter
    label=com.docker.compose.project=scratch-sigma` project check, then `compose -p scratch-sigma -f
    $docker_config/env.yml down`, whose `argv:` line ends with `down`: no `-v`, so every volume stays.

13. **Provision teardown.** Remove the removed layout that step 12 left, so stderr carries no stop warning, create
    four environments, and declare three handlers:

    ```bash
    rm -rf "$ws/.winter/config/winter-service-tmux"
    for env in lambda mu nu xi; do run "init-$env" ws init "$env" </dev/null; done
    cat >>"$ws/.winter/config.toml" <<EOF
    [[provision.data]]
    name = "db"
    scope = "feature-environment"
    apply = "true"
    destroy = "test ! -e $tree/fail-data && echo \"data \$WINTER_ENV\" >>$evidence/provision.log"
    [[provision.resource]]
    name = "bucket"
    scope = "feature-environment"
    apply = "true"
    destroy = "echo \"resource \$WINTER_ENV\" >>$evidence/provision.log"
    [[provision.resource]]
    name = "shared"
    scope = "workspace"
    apply = "true"
    destroy = "echo shared >>$evidence/provision.log"
    EOF
    run prov-dry ws destroy lambda --dry-run --json </dev/null
    run prov-dry-skip ws destroy lambda --dry-run --no-provision-teardown --json </dev/null
    run prov ws destroy lambda --json </dev/null
    cp "$evidence/provision.log" "$evidence/prov.log"
    run prov-skip ws destroy mu --no-provision-teardown </dev/null
    : >"$tree/fail-data"
    run prov-fail ws destroy nu </dev/null
    run prov-strict ws destroy xi --strict </dev/null
    kept() {
      {
        test -d "$ws/$2" && echo worktree
        grep -qx "# >>> winter-dir/$2 (managed by winter)" "$ws/.git/info/exclude" && echo block
        grep -q "^$2 = " "$ws/.winter/state.toml" && echo index
      } >"$evidence/$1.kept"
    }
    kept prov-strict xi
    cp "$evidence/provision.log" "$evidence/prov-strict.log"
    run prov-both ws destroy xi --strict --no-provision-teardown </dev/null
    ```

    Expect every `init-*` to exit 0, and:

    - `prov-dry`: exit 0; `would_provision_teardown` for `db` and for `bucket`, each with a detail that starts
      `destroy: `; a `provision_handler_warn` for `shared`; `provision_teardown_finished` with detail `ok`. There is no
      `provision.log`, and `lambda/` is kept.
    - `prov-dry-skip`: exit 0, and no action with `provision` in its name.
    - `prov`: exit 0; `prov.log` is exactly `data lambda` and `resource lambda`, with no `shared`; every `provision_`
      action comes before the first `worktree_removed`; `lambda/` is gone.
    - `prov-skip`: exit 0, `provision.log` unchanged, `mu/` gone.
    - `prov-fail`: exit 1; stderr names the data provision teardown with `failed with status 'error'`; `provision.log`
      gains `resource nu`; `nu/` is gone.
    - `prov-strict`: exit 1; stderr shows the data provision teardown failure and then `aborting destroy — provision
      teardown failed and --strict was set`; `prov-strict.log` gains `resource xi`; `prov-strict.kept` holds `worktree`,
      `block`, and `index`.
    - `prov-both`: exit 0, `provision.log` unchanged since `prov-strict.log`, `xi/` gone.

14. **Environment hooks.** Create three environments, then declare a standalone extension whose `on_env_destroy` hook
    reports where it runs and fails for `pi` and `rho`:

    ```bash
    for env in omicron pi rho; do run "init-$env" ws init "$env" </dev/null; done
    grep -E '^(omicron|pi|rho) = ' "$ws/.winter/state.toml" >"$evidence/hook.indexes"
    mkdir -p "$ws/hooker"
    printf '[hooks]\non_env_destroy = "hook"\n' >"$ws/hooker/winter-ext.toml"
    cat >"$ws/hooker/hook" <<'EOF'
    #!/bin/sh
    echo "$PWD|$WINTER_ENV|$WINTER_ENV_INDEX"
    test -e api/.git && echo api-present
    test "$WINTER_ENV" != pi && test "$WINTER_ENV" != rho
    EOF
    chmod +x "$ws/hooker/hook"
    printf '[[standalone_repository]]\nname = "hooker"\n' >>"$ws/.winter/config.toml"
    run hook-dry ws destroy omicron --dry-run --no-provision-teardown --json </dev/null
    run hook ws destroy omicron --no-provision-teardown --json </dev/null
    run hook-fail ws destroy pi --no-provision-teardown </dev/null
    kept hook-fail pi
    run hook-strict ws destroy rho --force --strict --json </dev/null
    kept hook-strict rho
    ```

    Expect all three `init-*` to exit 0, and:

    - `hook-dry`: exit 0, no event of `hooker`, and `omicron/` kept.
    - `hook`: exit 0; the events of `hooker` are `cmd_started` for `hook on_env_destroy`, the output lines
      `$ws/omicron|omicron|<index>`, with the index `hook.indexes` records for `omicron`, and `api-present`, then
      `cmd_completed` 0 and `hook_ran` at `$ws/omicron`, all before the first `worktree_removed`; `omicron/` is gone.
    - `hook-fail`: exit 1; stdout shows the hook's line for `pi` with its recorded index and `api-present`; stderr
      holds `[hooker] ERROR: hook on_env_destroy exited with code 1`; `pi/` is gone and `hook-fail.kept` is empty.
    - `hook-strict`: exit 1; the hook's error precedes a `repo_error` naming `on_env_destroy hook` and `--strict`.
      Earlier provision events remain in stdout; `hook-strict.kept` holds `worktree`, `block`, and `index`.

**Success.** Every step has the stated exit, streams, and state; nothing a step does not name changes in a sibling
environment or in `projects/`; and after the last step, `g -C "$tree/remote.git" show-ref | cmp -
"$evidence/refs.before"` exits 0. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing outside `$tree` is touched.

### `workspace:manual-ws-fetch`

Exercises `ws fetch` through the built binary: what it fetches and fast-forwards, its rows and events, and its
refusals. Use it when changing the source sync, the selection it makes, its results, or the command wiring. Component
tests cover the same contract automatically; this exercise checks the built binary against disposable repositories. It
needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
block below does so when run from the repository root, in one Bash shell without `set -e`. The remotes are local bare
repositories, and the binary is started by its path, only inside that workspace.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git)
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}")
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-ws-fetch.XXXXXX")
mkdir -p "$tree"/{home/.config,cache,tmp,git-template,evidence}
evidence=$tree/evidence ws=$tree/workspace
pin=(env -i "PATH=$(dirname "$git_bin"):/usr/bin:/bin"
  "HOME=$tree/home" "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache" "TMPDIR=$tree/tmp"
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 "GIT_TEMPLATE_DIR=$tree/git-template"
  "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  LC_ALL=C.UTF-8 NO_COLOR=1 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" "$git_bin" "$@"; }
mkdir -p "$ws/.winter"
{
  printf 'main_branch = "main"\nenv_aliases = ["alpha", "beta"]\n'
  for name in api web; do printf '[[project_repository]]\nname = "%s"\n' "$name"; done
  printf '[[standalone_repository]]\nname = "lib"\n'
} >"$ws/.winter/config.toml"
for name in api web lib; do
  g init -q -b main "$tree/seed-$name"
  printf 'fixture\n' >"$tree/seed-$name/README"
  g -C "$tree/seed-$name" add . && g -C "$tree/seed-$name" commit -qm seed
  g clone -q --bare "$tree/seed-$name" "$tree/$name.git"
  g -C "$tree/seed-$name" remote add origin "$tree/$name.git"
done
for name in api web; do
  g clone -q "$tree/$name.git" "$ws/projects/$name"
  for env in alpha beta; do
    g -C "$ws/projects/$name" worktree add -q --no-track -b "$env" "$ws/$env/$name" origin/main
  done
done
g clone -q "$tree/lib.git" "$ws/lib"
push() {
  date +%N >>"$tree/seed-$1/log"
  g -C "$tree/seed-$1" add . && g -C "$tree/seed-$1" commit -qm more && g -C "$tree/seed-$1" push -q origin main
  refs "$1" >"$evidence/$1.pushed"
}
refs() { g -C "$tree/$1.git" show-ref; }
for name in api web lib; do refs "$name" >"$evidence/$name.pushed"; done
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" "$binary" "$@") >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
rev() { g -C "$1" rev-parse "$2"; }
```

1. **Advance.** `rev "$ws/alpha/api" HEAD` and the same for `beta/api`, then `push api` and `run advance ws fetch`.
   Expect exit 0, empty stderr, and stdout `→ fetching`, `[project/api] ok (+1)` and `[project/web] up to date` in
   either order, a blank line, and `✓ fetch complete`. `rev "$ws/projects/api" HEAD` equals
   `rev "$tree/api.git" main`, and both worktree heads are as before.
2. **JSON.** `run json ws fetch --json`. With `jq -c .` every line parses: `fetch_started`, one `repo_fetched` per
   project with `scope` `project`, then `fetch_completed` with `success` true.
3. **Off main.** `g -C "$ws/projects/web" checkout -q -b side`, `push web`, then `run off ws fetch`. Expect exit 0, the
   stderr row `[project/web] warning: source checkout is on branch 'side', …`, `side` still checked out at its commit,
   and `rev "$ws/projects/web" origin/main` equal to `rev "$tree/web.git" main`.
4. **Cannot fast-forward.** `g -C "$ws/projects/api" commit -q --allow-empty -m local`, `push api`, then
   `run diverged ws fetch`. Expect exit 1, a stderr row `[project/api] error:`, `✗ fetch had errors` on stderr, and
   `[project/web]` still reported.
5. **Standalone.** `push lib`, then `run standalone ws fetch --standalone`: exit 0, `[standalone/lib] up to date`,
   `origin/main` of `lib` at the pushed commit, and its `HEAD` unchanged. `run all ws fetch --all`: exit 1, a row for
   `api`, `web`, and `lib`, with `[project/api] error:`.
6. **Nothing.** `run nothing ws fetch 'nomatch*/*'` exits 0 with `Nothing to fetch`. `run nothing-json ws fetch
   'nomatch*/*' --json` exits 0 with zero stdout bytes.
7. **Refusals.** `run both ws fetch --standalone alpha`, `run exclusive ws fetch --standalone --all`, and
   `run shape ws fetch a/b/c` each exit 1 with zero stdout bytes, and stderr names the fault.
8. **Nothing else changed.** `for name in api web lib; do refs "$name" | cmp - "$evidence/$name.pushed"; done` writes
   nothing: each remote holds the refs it had after the setup or the last `push` of the exercise.

**Success.** Every step has the stated exit, streams, and state. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-ws-pull`

Exercises `ws pull` through the built binary: what it integrates, its rows, events, hint, and refusals. Use it when
changing the order of a pull, the upstream it chooses, its results, or the command wiring. Component tests cover the
same contract automatically; this exercise checks the built binary against disposable repositories. It needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
setup block of [`workspace:manual-ws-fetch`](#workspacemanual-ws-fetch) does so and says what it makes; run it, and
then this, in the same shell:

```bash
for name in api web; do
  for env in alpha beta; do g -C "$ws/$env/$name" branch -q --set-upstream-to=origin/main; done
done
```

1. **Fast-forward.** `push api`, then `run ff ws pull`. Expect exit 0, empty stderr, `→ pulling`, one
   `[<env>/<repo>] fast_forwarded (+1)` row for each `api` worktree and `up_to_date (+0)` for each `web` one, a blank
   line, and `✓ pull complete`. Both `api` worktrees are at `rev "$tree/api.git" main`.
2. **Diverged.** `g -C "$ws/alpha/api" commit -q --allow-empty -m local`, `push api`, then `run diverged ws pull
   alpha/api`. Expect exit 1, stderr `[alpha/api] diverged: +1/-1` and `✗ pull had errors`, and on stdout the hint
   `retry with --merge or --rebase, or resolve with raw git`. `run merged ws pull --merge alpha/api`: exit 0 and
   `merged (+1)`.
3. **Dirty.** `printf 'mine\n' >"$ws/beta/web/log"`, `push web`, then `run dirty ws pull beta/web`: exit 1, a stderr
   row `[beta/web] blocked …`, and the file unchanged.
4. **Lock.** `: >"$ws/projects/api/.git/worktrees/api1/index.lock"`, where `api1` is the git directory of `beta/api`
   (`g -C "$ws/beta/api" rev-parse --git-dir`), `push api`, then `run lock ws pull '*/api'`. Expect exit 1,
   `[beta/api] error` with git's `index.lock': File exists` after it on stderr, and `alpha/api` still reported. Remove
   the lock.
5. **Remote gone.** `mv "$tree/web.git" "$tree/web.gone"`, then `run gone ws pull alpha/web --json`. Expect exit 1, one
   `refresh_failed` line naming `web`, then a `repo_synced` line for `alpha/web`, and `pull_completed` with `success`
   false. Move the remote back.
6. **Standalone.** `push lib`, then `run standalone ws pull --standalone`: exit 0, `[standalone/lib] fast_forwarded
   (+1)`.
7. **Refusals.** `run modes ws pull --merge --rebase` and `run scope ws pull --standalone alpha` each exit 1 with zero
   stdout bytes, and stderr names the fault.

**Success.** Every step has the stated exit, streams, and state. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-ws-merge`

Exercises `ws merge` through the built binary: what it merges and where, its results, and its refusals. Use it when
changing how it merges, the selection it makes, its results, or the command wiring. Component tests cover the same
contract automatically; this exercise checks the built binary against disposable repositories. It needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
block below does so when run from the repository root, in one Bash shell without `set -e`. The remotes are local bare
repositories, and the binary is started by its path, only inside that workspace.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git)
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}")
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-ws-merge.XXXXXX")
mkdir -p "$tree"/{home/.config,cache,tmp,git-template,evidence}
evidence=$tree/evidence ws=$tree/workspace
pin=(env -i "PATH=$(dirname "$git_bin"):/usr/bin:/bin"
  "HOME=$tree/home" "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache" "TMPDIR=$tree/tmp"
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 "GIT_TEMPLATE_DIR=$tree/git-template"
  "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  LC_ALL=C.UTF-8 NO_COLOR=1 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" "$git_bin" "$@"; }
mkdir -p "$ws/.winter"
{
  printf 'main_branch = "main"\nenv_aliases = ["alpha", "beta"]\n'
  printf '[[project_repository]]\nname = "api"\n'
  printf '[[project_repository]]\nname = "web"\nmain_branch = "trunk"\npinned = true\n'
  printf '[[standalone_repository]]\nname = "lib"\nref = "v1"\n'
  printf '[[standalone_repository]]\nname = "tool"\nref = "main"\n'
} >"$ws/.winter/config.toml"
printf '# untouched by ws merge\n' >"$ws/.winter/config.lock"
cp "$ws/.winter/config.lock" "$evidence/config.lock"
for name in api web lib tool; do
  g init -q -b main "$tree/seed-$name"
  printf 'fixture\n' >"$tree/seed-$name/README"
  g -C "$tree/seed-$name" add . && g -C "$tree/seed-$name" commit -qm seed
  g clone -q --bare "$tree/seed-$name" "$tree/$name.git"
done
for name in api web; do
  g clone -q "$tree/$name.git" "$ws/projects/$name"
  for env in alpha beta; do
    g -C "$ws/projects/$name" worktree add -q --no-track -b "$env" "$ws/$env/$name" origin/main
  done
done
g -C "$ws/projects/web" checkout -q -b trunk
g clone -q "$tree/lib.git" "$ws/lib" && g -C "$ws/lib" tag v1
g clone -q "$tree/tool.git" "$ws/tool"
commit() {
  printf '%s\n' "${3:-$(date +%N)}" >"$1/$2"
  g -C "$1" add . && g -C "$1" commit -qm "$2"
}
advance() {
  commit "$ws/projects/api" "api-$(date +%N)"
  commit "$ws/projects/web" "web-$(date +%N)"
}
g -C "$ws/tool" checkout -q -b v1 && commit "$ws/tool" next && g -C "$ws/tool" checkout -q main
advance
for name in api web lib tool; do
  commit "$tree/seed-$name" unfetched
  g -C "$tree/seed-$name" push -q "$tree/$name.git" main
done
refs() { g -C "$tree/$1.git" show-ref; }
tracked() {
  for clone in projects/api projects/web lib tool; do g -C "$ws/$clone" for-each-ref refs/remotes; done
}
for name in api web lib tool; do refs "$name" >"$evidence/$name.refs"; done
tracked >"$evidence/tracked.refs"
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" "$binary" "$@") >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
rev() { g -C "$1" rev-parse "$2"; }
parents() { g -C "$1" log -1 --format=%P | wc -w; }
```

1. **Fast-forward.** Note `rev "$ws/beta/api" HEAD` and the same for `beta/web`, then
   `run ff ws merge '{main}' 'alpha/*'`. Expect exit 0, empty stderr, and stdout `→ merging {main}`,
   `[alpha/api] fast-forwarded` and `[alpha/web] fast-forwarded` in either order, a blank line, and `✓ merge complete`.
   `alpha/api` is at `rev "$ws/projects/api" main`, `alpha/web` at `rev "$ws/projects/web" trunk`, and both `beta`
   heads are as before.
2. **JSON.** `advance`, then `run json ws merge '{main}' '*/*' --json`. With `jq -c .` every line parses:
   `merge_started` with `source_ref` `{main}`, four `repo_merged`, then `merge_completed` with `success` true.
3. **Bad token.** `run typo ws merge '{mian}' '*/*'` exits 1 with zero stdout bytes, and stderr names `{mian}`.
4. **Missing ref.** `g -C "$ws/projects/api" branch side main`, `g -C "$ws/projects/api" checkout -q side`,
   `commit "$ws/projects/api" side`, `g -C "$ws/projects/api" checkout -q main`, then `run side ws merge side '*/*'`.
   Expect exit 1, `[alpha/api] fast-forwarded` and `[beta/api] fast-forwarded` on stdout, and on stderr
   `skipped: source ref not found` for `alpha/web` and `beta/web`, then `✗ merge had errors`.
5. **Diverged.** `g -C "$ws/projects/api" merge -q --ff-only side`, `commit "$ws/projects/api" theirs`, and
   `commit "$ws/beta/api" mine`. `run diverged ws merge '{main}' beta/api` exits 1 with
   `[beta/api] diverged: +1/-1` on stderr, and `g -C "$ws/beta/api" rev-parse -q --verify MERGE_HEAD` exits 1.
   `run merged ws merge '{main}' beta/api --merge` exits 0 and `parents "$ws/beta/api"` is 2. Then
   `commit "$ws/projects/api" clash one`, `commit "$ws/beta/api" clash two`, and
   `run conflict ws merge '{main}' beta/api --merge`: exit 1, a `diverged:` row, no `MERGE_HEAD`, the head of
   `beta/api` as before the run, and `g -C "$ws/beta/api" status --porcelain` empty.
6. **No fast-forward.** `run noff ws merge '{main}' alpha/api --no-ff` exits 0 with
   `[alpha/api] merged (merge commit created)`, and `parents "$ws/alpha/api"` is 2.
7. **Pinned.** `g -C "$ws/alpha/api" reset -q --hard main`, `advance`, and note the head of `alpha/web`.
   `run exclude ws merge '{main}' alpha --exclude-pinned` exits 0 with `[alpha/web] skipped (pinned)`, and `alpha/web`
   has not moved. The row is dim on a terminal, and plain here, where stdout is a file. `advance`, note the head of
   `alpha/api`, and `run only ws merge '{main}' alpha --only-pinned`: exit 0, a row for `alpha/web` alone, and
   `alpha/api` has not moved.
8. **Standalones.** Note `rev "$ws/lib" HEAD`, then `run standalone ws merge v1 --standalone`. Expect exit 0,
   `[standalone/lib] held @ v1`, `[standalone/tool] fast-forwarded`, `lib` at the noted commit, `tool` at
   `rev "$ws/tool" v1`, and `cmp "$ws/.winter/config.lock" "$evidence/config.lock"` writes nothing.
9. **Refusals.** `run none ws merge side`, `run all ws merge side --all`,
   `run modes ws merge side alpha --ff-only --merge`,
   `run pinned ws merge side alpha --exclude-pinned --only-pinned`, and
   `run lone ws merge side --standalone --only-pinned` each exit 1 with zero stdout bytes, and stderr names the fault.
10. **Nothing fetched or pushed.** Each remote holds a commit its clone has not seen.
    `tracked | cmp - "$evidence/tracked.refs"` writes nothing, so nothing was fetched, and
    `for name in api web lib tool; do refs "$name" | cmp - "$evidence/$name.refs"; done` writes nothing, so nothing was
    pushed.

**Success.** Every step has the stated exit, streams, and state. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-ws-status`

Exercises `ws status` through the built binary: its text and document, the markers, the PATTERNS scoping of the exit,
`--fetch`, its refusals, and the nested workspaces of a nested project. Use it when changing the snapshot, its
document or text, its exit code, the nested reads, or the command wiring. Component tests cover the same contract automatically; this exercise checks the built binary against disposable
repositories. It needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
setup block of [`workspace:manual-ws-fetch`](#workspacemanual-ws-fetch) does so: run it, naming the tree
`manual-ws-status` in place of `manual-ws-fetch`. Then, in the same shell:

```bash
for env in alpha beta; do for name in api web; do g -C "$ws/$env/$name" push -q -u origin "$env"; done; done
for name in api web lib; do refs "$name" >"$evidence/$name.pushed"; done
revs() {
  for at in alpha/api alpha/web beta/api beta/web projects/api projects/web lib; do
    printf '%s %s %s\n' "$at" "$(rev "$ws/$at" HEAD)" "$(rev "$ws/$at" origin/main)"
  done
}
revs >"$evidence/revs"
```

1. **Clean.** `run clean ws status`: exit 0, empty stderr, and `Env: alpha` and `Env: beta`, each over a
   `REPO BRANCH UPSTREAM SYNC DIRTY` table with `api` and `web`. `run topic context ws/status` exits 0 and its text
   agrees with what the steps below show.
2. **JSON.** `run json ws status --json`: exit 0. `jq -e '.schema_version == 1 and (.environments | length) == 2 and
   .environments[0].extensions == {}' "$evidence/json.stdout"` succeeds, and `jq -c '.environments[].worktrees[] | keys'`
   names, on every row, exactly the 15 required keys of `WorktreeSnapshot` in
   `crates/core/tests/data/ws-status-v1.json`.
3. **Markers.** `g -C "$ws/alpha/api" checkout -q --detach`; `g -C "$ws/beta/web" checkout -q --orphan fresh &&
   g -C "$ws/beta/web" rm -rqf .`; `g -C "$ws/alpha/web" config branch.alpha.merge refs/heads/nothere`. Then
   `run markers ws status`: exit 0, with rows holding `(detached)`, `fresh (unborn)`, and `origin/nothere (not
   fetched)`. Restore with `g -C "$ws/alpha/api" checkout -q alpha`, `g -C "$ws/beta/web" checkout -qf beta`, and
   `g -C "$ws/alpha/web" config branch.alpha.merge refs/heads/alpha`.
4. **Parked.** `g -C "$ws/beta/api" checkout -q -b parked`, then `run parked ws status --json`: the `api` row of `beta`
   has `branch` `parked`. Restore with `g -C "$ws/beta/api" checkout -q beta`.
5. **Scoping.** `printf x >"$ws/alpha/api/new"`, `printf x >"$ws/projects/web/stray"`, and
   `g clone -q "$tree/api.git" "$ws/projects/ghost"`. `run dirty ws status` exits 1, and `run scoped ws status beta`
   exits 0. `run unscoped-json ws status --json`: `workspace.orphans` names `projects/ghost` and
   `workspace.drift_undeclared` holds `ghost`. Remove the two files and the clone.
6. **Fetch.** First, nothing so far has changed a remote or a checkout: for each of `api`, `web`, and `lib`,
   `refs "$name" | cmp - "$evidence/$name.pushed"` writes nothing, and `revs | cmp - "$evidence/revs"` writes nothing.
   `push api`, then `run nofetch ws status`: `rev "$ws/projects/api" origin/main` has not moved. `run fetch ws status
   --fetch`: exit 0, stdout holds `→ fetching`, `[project/api] ok (+1)`, `[project/web] up to date`, and
   `✓ fetch complete` before the tables, and `rev "$ws/projects/api" HEAD` equals `rev "$tree/api.git" main`.
   `run fetch-json ws status --fetch --json`: every line parses with `jq -c .`, the first is `fetch_started`, and the
   last has `schema_version` 1.
7. **Remote gone.** `mv "$tree/web.git" "$tree/web.gone"`, then `run gone ws status --fetch`: exit 1, stderr holds
   `[project/web] error:` and `✗ fetch had errors`, and stdout still holds the tables. Move it back.
8. **Refusals.** `run unknown ws status nope` exits 2 with zero stdout bytes, and stderr names `nope`.
   `run nomatch ws status 'zz*/*'` exits 2 with `no worktrees match: zz*/*` on stderr. `run shape ws status a/b/c` exits
   1 with zero stdout bytes. Copy `.winter/config.toml` aside and append `[[` to it: `run badcfg ws status` and
   `run badcfg-fetch ws status --fetch` each exit 1 with zero stdout bytes. Restore the copy.

9. **Nested.** Declare `api` nested, ignore `.winter/` in its worktrees, give each `api` worktree a nested workspace,
   and put a stand-in `winter` first on the pinned `PATH`. It notes each call and writes the document left in the
   directory it runs in, and fails when there is none. In `alpha` the document has a dirty worktree, in `beta` a branch
   with no upstream that is ahead.

   ```bash
   sed -i '/^name = "api"$/a nested = true' "$ws/.winter/config.toml"
   mkdir -p "$ws/projects/api/.git/info" "$tree/bin"
   printf '.winter/\n' >>"$ws/projects/api/.git/info/exclude"
   cat >"$tree/bin/winter" <<SH
   #!/bin/sh
   printf '%s|%s\n' "\$(pwd -P)" "\$*" >>'$evidence/winter-calls'
   test -f .winter/document || { echo 'no document' >&2; exit 2; }
   cat .winter/document
   SH
   chmod +x "$tree/bin/winter"
   pin[2]="PATH=$tree/bin:${pin[2]#PATH=}"
   child() {
     mkdir -p "$ws/$1/api/.winter" && : >"$ws/$1/api/.winter/config.toml"
     printf '{"schema_version":1,"workspace":{"root_path":"%s"},"projects":[],"standalones":[],' "$ws/$1/api" \
       >"$ws/$1/api/.winter/document"
     printf '"environments":[{"name":"one","worktrees":[{"repo":"app","dirty":%s,"ahead":%s,%s}]}]}\n' "$2" "$3" \
       '"tracking_ahead":0,"upstream":null' >>"$ws/$1/api/.winter/document"
   }
   child alpha 1 0
   child beta 0 1
   ```

   - `run nested-json ws status --json alpha beta` exits 1, and `jq -c '.environments[].worktrees[] | [.repo, .nested]'`
     gives `alpha`'s `api` the member `{"dirty":true,"env_count":1,"error":null,"unpushed":false}` in some key order,
     `beta`'s the same with `dirty` false and `unpushed` true, and each `web` row `null`.
   - `run nested ws status alpha beta` exits 1, with the lines `  api (nested): 1 env, dirty` under the table of `alpha`
     and `  api (nested): 1 env, unpushed` under that of `beta`.
   - `run nested-unpushed ws status beta` exits 0.
   - `: >"$evidence/winter-calls"`, then `run nested-web ws status '*/web'` exits 0 and `winter-calls` stays empty.
   - `rm "$ws/beta/api/.winter/document"`, then `run nested-failed ws status beta` exits 1 with a line starting
     ``  api (nested): unreadable — `winter ws status --json` failed``.
   - `rm "$ws/beta/api/.winter/config.toml"`, empty `winter-calls`, then `run nested-noconfig ws status beta` exits 1
     with a line starting `  api (nested): unreadable — nested workspace at` and ending
     `has no .winter/config.toml; refusing to run winter there`, and `winter-calls` stays empty.

**Success.** Every step has the stated exit, streams, and state. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-ws-diff`

Exercises `ws diff` through the built binary: its modes, its text, that its output applies, and its
refusals. Use it when changing what it reads or writes, the selection it makes, or its command wiring. Component
tests cover the same contract automatically; this exercise checks the built binary against disposable repositories. It
needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
setup block of [`workspace:manual-ws-connect`](#workspacemanual-ws-connect) does so and says what it makes; run it, and
then this, in the same shell:

```bash
printf 'api\n' >"$ws/alpha/api/README"
printf 'web\n' >"$ws/alpha/web/README"
printf 'staged\n' >"$ws/beta/api/new file" && g -C "$ws/beta/api" add .
printf 'committed\n' >"$ws/beta/web/README" && g -C "$ws/beta/web" commit -qam change
printf 'untracked\n' >"$ws/alpha/api/untracked"
```

1. **Unstaged.** `run plain ws diff`: exit 0, empty stderr, `=== api ===` and `=== web ===` over diffs of `a/api/README`
   and `a/web/README`, no environment line, and no `untracked`.
2. **Staged and branch.** `run staged ws diff --staged`: exit 0, `=== api ===` over one diff, which adds `new file`.
   `run branch ws diff --branch`: exit 0, `=== web (+1 commit) ===` over one diff, of `a/web/README`.
3. **Environments.** `g -C "$ws/beta/api" reset -q` and `printf 'more\n' >"$ws/beta/web/README"`, then
   `run envs ws diff`: `alpha` and `beta` stand above their repositories, with a blank line between the two.
4. **Apply.** `run patch ws diff alpha --no-headers`, then `cp -r "$ws/alpha" "$tree/copy"`,
   `for repo in api web docs; do printf 'fixture\n' >"$tree/copy/$repo/README"; rm "$tree/copy/$repo/.git"; done`, and
   `(cd "$tree/copy" && g apply "$evidence/patch.stdout")`. Expect exit 0, and `README` of `api` and `web` equal to
   those of `alpha`.
5. **JSON and missing.** `rm -rf "$ws/beta/api"`, then `run json ws diff --json`: exit 0, the missing-on-disk warning
   for `beta/api`, and with `jq` `patterns` `["*/*"]`, `mode` `uncommitted`, one result per environment, and `missing`
   naming `beta/api` as `absent`.
6. **Failure.** `g -C "$ws/alpha/web" update-ref -d refs/remotes/origin/main`, then `run failed ws diff alpha --branch`:
   exit 1, zero stdout bytes, and `diff failed for web` on stderr.
7. **Refusals.** `run both ws diff --staged --branch`, `run shape ws diff a/b/c`, and `run unknown ws diff nope`: each
   exits 1 with zero stdout bytes.
8. **Rename and user settings.** `g -C "$ws/alpha/docs" mv README MOVED`, then
   `g -C "$ws/projects/docs" config color.ui always` and `g -C "$ws/projects/docs" config diff.external true`.
   `run rename ws diff alpha/docs --staged --no-headers`: exit 0, stdout with no escape character, a deletion of
   `a/docs/README` and an addition of `b/docs/MOVED`. `cp -r "$ws/alpha/docs" "$tree/docs"`, then
   `mkdir "$tree/renamed" && mv "$tree/docs" "$tree/renamed/docs"`, `rm "$tree/renamed/docs/.git"`,
   `mv "$tree/renamed/docs/MOVED" "$tree/renamed/docs/README"`, and
   `(cd "$tree/renamed" && g apply "$evidence/rename.stdout")`: exit 0, with `docs/MOVED` there and `docs/README` gone.

**Success.** Every step has the stated exit, streams, and state. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-ws-push`

Exercises `ws push` through the built binary: what it pushes and where, the local copies it moves, its results, and its
refusals. Use it when changing what it pushes, the selection it makes, its results, or the command wiring. Component
tests cover the same contract automatically; this exercise checks the built binary against disposable repositories. It
needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
block below does so when run from the repository root, in one Bash shell without `set -e`. The remotes are local bare
repositories, one for each repository, and the binary is started by its path, only inside that workspace.

```bash
cargo build --workspace --locked || exit 1
binary=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git)
base=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}")
p=$base
while :; do
  if test -e "$p/.git" || test -e "$p/.winter/config.toml" ||
     { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
    printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; exit 1
  fi
  test "$p" = / && break
  p=$(dirname "$p")
done
tree=$(mktemp -d "$base/manual-ws-push.XXXXXX")
mkdir -p "$tree"/{home/.config,cache,tmp,git-template,evidence}
evidence=$tree/evidence ws=$tree/workspace
pin=(env -i "PATH=$(dirname "$git_bin"):/usr/bin:/bin"
  "HOME=$tree/home" "XDG_CONFIG_HOME=$tree/home/.config" "XDG_CACHE_HOME=$tree/cache" "TMPDIR=$tree/tmp"
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 "GIT_TEMPLATE_DIR=$tree/git-template"
  "GIT_CEILING_DIRECTORIES=$base" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  LC_ALL=C.UTF-8 NO_COLOR=1 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" "$git_bin" "$@"; }
mkdir -p "$ws/.winter"
{
  printf 'main_branch = "main"\nenv_aliases = ["alpha", "beta"]\n'
  printf '[[project_repository]]\nname = "%s"\n' api web docs
  printf 'pinned = true\n'
  printf '[[standalone_repository]]\nname = "lib"\n[[standalone_repository]]\nname = "tool"\nref = "v1"\n'
} >"$ws/.winter/config.toml"
for name in api web docs lib tool; do
  g init -q -b main "$tree/seed-$name"
  printf 'fixture\n' >"$tree/seed-$name/README"
  g -C "$tree/seed-$name" add . && g -C "$tree/seed-$name" commit -qm seed
  if test "$name" = tool; then g -C "$tree/seed-$name" tag v1; fi
  g clone -q --bare "$tree/seed-$name" "$tree/$name.git"
done
for name in api web docs; do
  g clone -q "$tree/$name.git" "$ws/projects/$name"
  for env in alpha beta; do
    g -C "$ws/projects/$name" worktree add -q --no-track -b "$env" "$ws/$env/$name" origin/main
  done
done
g clone -q "$tree/lib.git" "$ws/lib"
g clone -q "$tree/tool.git" "$ws/tool" && g -C "$ws/tool" checkout -q --detach v1
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" "$binary" "$@") >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
rev() { g -C "$1" rev-parse "$2"; }
refs() { g -C "$tree/$1.git" show-ref; }
keep() { local name; for name in api web docs lib tool; do refs "$name" >"$evidence/$name.refs"; done; }
same() { local name; for name in api web docs lib tool; do refs "$name" | cmp - "$evidence/$name.refs"; done; }
commit() { date +%N >>"$1/log" && g -C "$1" add log && g -C "$1" commit -qm "${2:-work}"; }
keep
```

1. **Nothing.** `run nothing ws push`: exit 0, stdout `No repos with commits to push`.
2. **No upstream.** `commit "$ws/alpha/api"`, then `run noup ws push alpha`: exit 1, the `api` row reads
   `no upstream` with ``no upstream — run `winter ws connect` first``, and the last line is
   `! push had errors or skipped envs`. `same` writes nothing.
3. **Connect and push.** `run connect ws connect alpha feat/x`, then `run pushed ws push alpha`: exit 0, `api` shows
   `yes` and `1`, `web` shows `up to date`, and the last line is `✓ push complete`. `rev "$tree/api.git" feat/x`
   equals `rev "$ws/alpha/api" HEAD`. Then `keep`.
4. **Level.** `run level ws push alpha/api --json`: exit 0, and with `jq` `api` has `status` `up_to_date` and `pushed`
   false. `same` writes nothing.
5. **Local copy.** `g -C "$ws/projects/api" fetch -q origin && g -C "$ws/projects/api" branch -q feat/x origin/feat/x`,
   then `commit "$ws/alpha/api"` and `run ff ws push alpha/api`: the `LOCAL` column reads `feat/x +1`, and
   `rev "$ws/projects/api" feat/x` equals `rev "$tree/api.git" feat/x`. Give the copy a commit of its own:
   `g -C "$ws/projects/api" worktree add -q "$tree/side" feat/x`, `commit "$tree/side" own`, then
   `g -C "$ws/projects/api" worktree remove "$tree/side"`. Note `rev "$ws/projects/api" feat/x`,
   `commit "$ws/alpha/api"`, and `run sync ws push alpha/api`: exit 0, `yes` beside `feat/x skipped (not in sync)`,
   and the copy is where it was.
6. **Pinned.** `g -C "$ws/projects/docs" config push.default upstream`,
   `g -C "$ws/alpha/docs" branch -q --set-upstream-to=origin/main`, and `commit "$ws/alpha/docs"`. Then
   `run pinned ws push alpha/docs`: exit 1 and
   `! alpha: 1 pinned repo(s) with commits skipped — use --include-pinned or --only-pinned`.
   `commit "$ws/alpha/web"` and `run beside ws push alpha`: exit 0, with a `docs` row `skipped (pinned)`.
   `run include ws push alpha/docs --include-pinned`: exit 0, `rev "$tree/docs.git" main` equals
   `rev "$ws/alpha/docs" HEAD`, and `LOCAL` reads `main +1`, with `rev "$ws/projects/docs" HEAD` there too. Then
   `printf 'changed\n' >"$ws/projects/docs/README"`, `commit "$ws/alpha/docs"`, and
   `run dirty ws push alpha/docs --only-pinned`: exit 0 and `main skipped (dirty)`.
7. **Standalones.** `commit "$ws/lib"`, then `run sa ws push --standalone`: exit 0, `lib` shows `yes` and `1`, `tool`
   shows `held`, and `rev "$tree/lib.git" main` equals `rev "$ws/lib" HEAD`. Then `rm -rf "${ws:?}/lib"` and
   `run sa-missing ws push --standalone --json`: exit 0, the missing-on-disk warning on stderr, and with `jq` `missing`
   names `lib` as `absent`.
8. **Unreachable remote.** `printf '#!/bin/sh\nexec sleep 60\n' >"$tree/slow-ssh" && chmod +x "$tree/slow-ssh"`,
   `g -C "$ws/projects/web" remote set-url origin ssh://fixture.invalid/web.git`, `commit "$ws/beta/web"`, and
   `run connect-beta ws connect beta/web feat/y`. Then `saved=("${pin[@]}")`,
   `pin+=("GIT_SSH_COMMAND=$tree/slow-ssh" WINTER_GIT_TIMEOUT_S=0.5)`, and `time run slow ws push beta/web`. Expect exit
   1, a `failed` row that holds `Timeout:`, two `transient git error` warnings on stderr, and under 15 s. No name is
   resolved: git hands the host to the stand-in. Afterwards `pin=("${saved[@]}")` and
   `g -C "$ws/projects/web" remote set-url origin "$tree/web.git"`.
9. **Refusals.** `keep`, then `run a ws push --standalone alpha`, `run b ws push --standalone --include-pinned`,
   `run c ws push --standalone --all`, `run d ws push --include-pinned --only-pinned`, and `run e ws push a/b/c`: each
   exits 1 with zero stdout bytes, and stderr names the fault.
10. **Nothing else changed.** `same` writes nothing: no refusal changed a remote.

**Success.** Every step has the stated exit, streams, and state. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-ws-reset`

Exercises `ws reset` through the built binary: what it moves and leaves, its preview and prompt, its refusals, and its
results. Use it when changing the selection it makes, the preflight, the reset, its results, or the command wiring.
Component tests cover the same contract automatically; this exercise checks the built binary against disposable
repositories. It needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
setup block of [`workspace:manual-ws-connect`](#workspacemanual-ws-connect) does so and says what it makes; run it, and
then this, in the same shell:

```bash
run connect ws connect 'alpha/*' main
printf 'local\n' >"$ws/alpha/api/local" && g -C "$ws/alpha/api" add . && g -C "$ws/alpha/api" commit -qm local
printf 'edited\n' >"$ws/alpha/web/README"
printf 'staged\n' >"$ws/beta/api/README" && g -C "$ws/beta/api" add README
g -C "$ws/projects/api" branch -q only-api origin/main
tip() { g -C "$ws/$1" rev-parse HEAD; }
state() {
  local at
  for at in alpha/api alpha/web alpha/docs beta/api beta/web; do
    printf '%s %s\n' "$at" "$(tip "$at")"
    g -C "$ws/$at" status --porcelain=v1 --branch
    g -C "$ws/$at" diff HEAD
    g -C "$ws/$at" config --get-regexp '^branch\.(alpha|beta)\.'
  done
}
state >"$evidence/state.before"
```

`connect.exit` is 0.

1. **Dry run.** `run dry ws reset 'alpha/*' 'origin/{main}' --dry-run </dev/null`. Expect exit 0, empty stderr, no
   prompt, `alpha/api` and `alpha/web` as `reset` to `origin/main`, a `would reset` line, and a `state` equal to
   `state.before`.
2. **Declined.** `run declined ws reset 'alpha/*' 'origin/{main}' --hard < <(printf 'n\n')`. Expect exit 1, `aborted`
   on stderr, a stdout of `This will hard-reset 2 worktree(s): alpha/api, alpha/web` and then `Continue? [y/N]: `, and a
   `state` equal to `state.before`.
3. **Refused.** `run refused ws reset 'alpha/*' 'origin/{main}' --hard < <(printf 'y\n')`. Expect exit 1, the prompt,
   `alpha/api` as `refused-abandonment` and `alpha/web` as `refused-dirty` on stdout, a stderr that says nothing changed
   and names `--force`, and a `state` equal to `state.before`.
4. **Forced, JSON.** Note `tip alpha/api` and `tip alpha/web`, then
   `run forced ws reset 'alpha/*' 'origin/{main}' --hard --force --json </dev/null`. Expect exit 0, empty stderr, and
   every stdout line parsing with `jq -c .`: `reset_started`, one `repo_reset` for `api` and one for `web`, each `reset`
   with `previous` the noted id, and `reset_completed` with `success` true; no line names `docs`. Both tips are
   `origin/main`, `alpha/web/README` holds `fixture`, `alpha/api/local` is gone, and `get alpha/api branch.alpha.merge`
   is `refs/heads/main`.
5. **Mixed.** Note `tip beta/api`, then `run mixed ws reset beta/api 'HEAD~0' --mixed </dev/null`. Expect exit 0, no
   prompt, `reset`, and the noted id as the previous commit. `g -C "$ws/beta/api" diff --cached --quiet` exits 0, and
   `beta/api/README` still holds `staged`.
6. **Ambiguous sha.** `state >"$evidence/state.kept"`, then `run sha ws reset 'beta/*' abc1234 </dev/null`. Expect exit
   1, `refused-ambiguous-sha` for `beta/api` and `beta/web`, a stderr that says to target one worktree, and a `state`
   equal to `state.kept`.
7. **Refusals.** `run both ws reset beta HEAD --soft --hard` and `run one ws reset HEAD`. Each exits 1 with zero stdout
   bytes, stderr names the fault, and a `state` equals `state.kept`.
8. **Missing ref.** `run missing ws reset 'beta/*' only-api </dev/null`. Expect exit 1, `refused-missing-ref` for
   `beta/web` alone, a stderr that says to fetch, and a `state` equal to `state.kept`.

**Success.** Every step has the stated exit, streams, and state; and after step 8,
`g -C "$tree/remote.git" show-ref | cmp - "$evidence/remote.before"` exits 0. Keep the evidence under
`$BLIZZARD_TMPDIR`; nothing outside `$tree` is touched.

### `workspace:manual-ws-clean`

Exercises `ws clean` through the built binary: what it removes and keeps, its preview and prompt, its refusal of a bare
`--json`, a run that stops, and its results. Use it when changing the selection it makes, the listing, the removal, its
results, or the command wiring. Component tests cover the same contract automatically; this exercise checks the built
binary against disposable repositories. It needs `jq`, and a user other than root.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
setup block of [`workspace:manual-ws-connect`](#workspacemanual-ws-connect) does so and says what it makes; run it, and
then this, in the same shell:

```bash
printf '*.log\n' >"$ws/alpha/api/.gitignore"
g -C "$ws/alpha/api" add .gitignore && g -C "$ws/alpha/api" commit -qm ignore
mkdir -p "$ws/alpha/api/build" "$ws/alpha/api/empty" "$ws/beta/api/locked"
for file in alpha/api/scratch.txt alpha/api/build/out.txt alpha/api/keep.log alpha/web/web.txt alpha/docs/docs.txt \
  beta/api/gone.txt beta/api/locked/held.txt beta/web/kept.txt; do
  printf 'content\n' >"$ws/$file"
done
printf 'edited\n' >"$ws/alpha/api/README"
chmod 0555 "$ws/beta/api/locked"
state() {
  local at
  for at in alpha/api alpha/web alpha/docs beta/api beta/web; do
    printf '%s\n' "$at"
    g -C "$ws/$at" status --porcelain=v1 --ignored -uall
    g -C "$ws/$at" diff HEAD
    (cd "$ws/$at" && find . -name .git -prune -o -print | sort)
  done
}
state >"$evidence/state.before"
```

1. **Dry run.** `run dry ws clean alpha --dry-run </dev/null`. Expect exit 0, empty stderr, no prompt, `alpha/api (3)`
   with `build/`, `empty/`, and `scratch.txt`, `alpha/web (1)` with `web.txt`, a line that says nothing was removed, no
   mention of `keep.log` or `docs`, and a `state` equal to `state.before`.
2. **JSON refused.** `run bare ws clean alpha --json </dev/null`. Expect exit 1, zero stdout bytes, a stderr that names
   `--force` and `--dry-run`, and an unchanged `state`.
3. **Declined.** `run declined ws clean alpha < <(printf 'n\n')` and `run ended ws clean alpha </dev/null`. Each exits
   1 with `aborted` on stderr and a stdout that lists every path per worktree, says the removal cannot be undone, and
   ends with `Continue? [y/N]: `. `state` is unchanged.
4. **One worktree still asks.** `run one ws clean alpha/web </dev/null`. Expect exit 1, the prompt, and an unchanged
   `state`.
5. **Forced, JSON.** `run forced ws clean alpha --force --json </dev/null`. Expect exit 0, empty stderr, and every
   stdout line parsing with `jq -c .`: `clean_started` with `dry_run` false, `repo_clean` for `api` with its three
   paths and for `web`, and `clean_completed` with `success` true and `total` 4. The untracked content of `alpha/api`
   and `alpha/web` is gone; `alpha/api/keep.log`, the edit of `alpha/api/README`, and `alpha/docs/docs.txt` remain.
6. **Nothing to clean, and nothing matched.** `run empty ws clean alpha --force` exits 0 with `Nothing to clean` and no
   prompt. `run nomatch ws clean 'alpha/nomatch*'` exits 0 with `No worktrees matched: alpha/nomatch*`.
7. **Stopped.** `run stopped ws clean beta --force </dev/null`. Expect exit 1, a `beta/api` listing that names
   `gone.txt`, a stdout that says it stopped on `beta/api` with git's message, that the listed paths are gone for good,
   and that `beta/web` was not reached; `beta/web/kept.txt` remains. Afterwards `chmod 0755 "$ws/beta/api/locked"`.

**Success.** Every step has the stated exit, streams, and state; and after step 7,
`g -C "$tree/remote.git" show-ref | cmp - "$evidence/remote.before"` exits 0. Keep the evidence under
`$BLIZZARD_TMPDIR`; nothing outside `$tree` is touched.

### `workspace:manual-ws-checkout`

Exercises `ws checkout` through the built binary: what it moves and tracks, its refusals, `--force` and `--new`, a run
that stops, and its results. Use it when changing its checks, its writes, the selection it makes, its results, or the
command wiring. Component tests cover the same contract automatically; this exercise checks the built binary against
disposable repositories. It needs `jq`.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
setup block of [`workspace:manual-ws-connect`](#workspacemanual-ws-connect) does so and says what it makes; run it, and
then this, in the same shell. It adds the branch `feat/x`, with one new file `added.txt`, to the remote alone, so that
no clone has `origin/feat/x` until it fetches.

```bash
g -C "$tree/seed" checkout -q -b feat/x
printf 'added\n' >"$tree/seed/added.txt"
g -C "$tree/seed" add . && g -C "$tree/seed" commit -qm added
g -C "$tree/seed" push -q "$tree/remote.git" feat/x
g -C "$tree/remote.git" show-ref >"$evidence/remote.before"
rev() { g -C "$ws/$1" rev-parse "$2"; }
heads() { local wt; for wt in {alpha,beta}/{api,web,docs}; do rev "$wt" HEAD; done; }
```

1. **Unknown branch.** `heads >"$evidence/heads.before"`, then `run unknown ws checkout alpha feat/x`. Expect exit 1,
   the `api` and `web` rows `refused-unknown-branch`, and a last line that names `winter ws fetch` and `--new`.
   `heads | cmp - "$evidence/heads.before"` exits 0.
2. **Adopt.** `g -C "$ws/projects/api" fetch -q origin`, then `run adopt ws checkout alpha feat/x`. Expect exit 0,
   `api` `reset-feature`, `web` `reset-main`, the previous commits of both, and the last line
   `✓ Checked out alpha → feat/x (1 to feature, 1 from main)`. `rev alpha/api HEAD` equals
   `rev alpha/api origin/feat/x`. In `alpha/api` and `alpha/web`, `get` reads `branch.alpha.remote` as `origin`,
   `branch.alpha.merge` as `refs/heads/feat/x`, and `push.default` as `upstream`; in `alpha/docs`
   `branch.alpha.merge` is unset, and its `HEAD` is where it was. The remote's `show-ref` equals `remote.before`.
3. **Untracked in the way.** `printf 'mine\n' >"$ws/beta/api/added.txt"` and `heads >"$evidence/heads.before"`, then
   `run blocked ws checkout beta feat/x --json`. Expect exit 1 and, with `jq`, `aborted` true and one row, `api`, with
   `result` `refused-untracked` and `blocking` `["added.txt"]`. The file still reads `mine`, and
   `heads | cmp - "$evidence/heads.before"` exits 0. Then `run forced ws checkout beta feat/x --json --force`: exit 0,
   `aborted` false, `missing` `[]`, each row with `previous.head` and `previous.branch` set and `error` and `blocking`
   null, and the file reads `added`.
4. **Dirty and abandonment.** `printf 'changed\n' >"$ws/alpha/api/README"`,
   `g -C "$ws/alpha/web" commit -q --allow-empty -m work`, and `heads >"$evidence/heads.before"`, then
   `run refused ws checkout alpha feat/x`. Expect exit 1, `api` `refused-dirty`, `web` `refused-abandonment`, a last
   line that names `--force`, and `heads | cmp - "$evidence/heads.before"` exiting 0. Then
   `run discard ws checkout alpha feat/x --force`: exit 0, and `README` of `alpha/api` reads `fixture`.
5. **New and tokens.** `run new ws checkout alpha feat/new --new`: exit 0, every row `reset-main`, and `get` reads
   `branch.alpha.merge` in `alpha/api` as `refs/heads/feat/new`. `run token ws checkout alpha '{main}'`: exit 0, and it
   reads `refs/heads/main`.
6. **Stopped.** `: >"$ws/projects/api/.git/config.lock"`, then `run stopped ws checkout alpha feat/x --json`. Expect
   exit 1 and, with `jq`, `aborted` false, `api` `failed` with `previous` and `error`, and `web` `unattempted` with
   `previous` null. `rev alpha/api HEAD` equals `rev alpha/api origin/feat/x`, while `branch.alpha.merge` still reads
   `refs/heads/main`. Then `run stopped-text ws checkout alpha feat/x --force`, with `--force` because `api` now holds
   the commit of `feat/x` while it tracks `main`: exit 1, stdout holding `alpha stopped at api`, a line saying `api` is
   on `origin/feat/x` with its old tracking, and `Not attempted: web`. Remove the lock.
   `run recover-refused ws checkout alpha feat/x` exits 1 with `api` `refused-abandonment`. Then
   `run recover-connect ws connect alpha/api feat/x` and `run recovered ws checkout alpha feat/x`: both exit 0.
7. **Ignored.** `mkdir -p "$ws/projects/api/.git/info"`,
   `printf 'added.txt\n' >>"$ws/projects/api/.git/info/exclude"`, `run away ws checkout beta '{main}'`,
   `printf 'mine\n' >"$ws/beta/api/added.txt"`, and `run ignored ws checkout beta feat/x`: exit 0, and the file reads
   `added`.
8. **Moved, then failed.** `g -C "$ws/alpha/api" commit -q --allow-empty -m local` and note `rev alpha/api HEAD`. Make
   the hook `$ws/projects/api/.git/hooks/post-checkout` an executable `#!/bin/sh` script that runs `exit 1`, then
   `run hook ws checkout alpha feat/x --force --json`: exit 1 and, with `jq`, `api` `failed` with `previous.head` the
   noted commit, and `web` `unattempted`. `rev alpha/api HEAD` equals `rev alpha/api origin/feat/x`. Remove the hook,
   then `run hook-connect ws connect alpha/api feat/x` and `run hook-again ws checkout alpha feat/x`: both exit 0.
9. **Files alone.** `run level ws checkout alpha '{main}'`, `: >"$ws/projects/api/.git/refs/heads/alpha.lock"`, and
   `run files ws checkout alpha feat/x --json`: exit 1, `api` `failed` with `previous` null, `rev alpha/api HEAD` equal
   to `rev alpha/api origin/main`, and `added.txt` in `alpha/api`. Remove the lock, `g -C "$ws/alpha/api" reset -q --hard`,
   and `run files-again ws checkout alpha feat/x`: exit 0.
10. **Refusals.** `heads >"$evidence/heads.before"`, then:

   ```bash
   run glob ws checkout 'a*' feat/x
   run unknown-env ws checkout nope feat/x
   run one ws checkout alpha
   run name ws checkout alpha feat/x~1 --force
   heads | cmp - "$evidence/heads.before"
   ```

   `glob`, `unknown-env`, and `name` exit 1, `one` exits 2, each writes zero stdout bytes, and `cmp` exits 0.

**Success.** Every step has the stated exit, streams, and state. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-provision`

Exercises `provision` and `clean` through the built binary: what they run and in which order, their refusals and
selection, their preview, the handling of shared destructive commands and required services, and what SIGINT does to a
run. Use it when changing the selection they make, their refusals, how a run is made or interrupted, their results, or
the command wiring. Component tests cover the same contract automatically, except SIGINT, which
[no test sends](../standards/testing.md#what-a-test-never-does): case 10 is the only exercise of it end to end. It needs
`jq` and bash on Linux.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run. The
setup block of [`workspace:manual-ws-connect`](#workspacemanual-ws-connect) does so and says what it makes; run it, and
then this, in the same shell. It records the env indexes, without which no handler of a feature env can run, and
declares handlers that each append what they ran to `$log`. `step` runs the binary as `run` does, with an empty stdin,
and keeps the log of that run alone:

```bash
printf '[env_index]\nalpha = 1\nbeta = 2\n' >"$ws/.winter/state.toml"
log=$evidence/handlers.log
cat >>"$ws/.winter/config.toml" <<EOF

[[provision.dependency]]
scope = "feature-environment"
apply = 'echo "dependency apply \$WINTER_ENV" >>$log'

[[provision.resource]]
scope = "workspace"
name = "db"
apply = 'echo "resource apply workspace" >>$log'
destroy = 'echo "resource destroy workspace" >>$log'

[[provision.resource]]
scope = "feature-environment"
apply = 'echo "resource apply \$WINTER_ENV" >>$log'
destroy = 'echo "resource destroy \$WINTER_ENV" >>$log'
clean = 'echo "resource clean \$WINTER_ENV" >>$log'

[[provision.data]]
scope = "feature-environment"
apply = 'echo "data apply \$WINTER_ENV" >>$log'
EOF
cp "$ws/.winter/config.toml" "$tree/config.base"
step() {
  : >"$log"
  run "$@" </dev/null
  cp "$log" "$evidence/$1.log"
}
```

1. **Chain.** `step chain provision alpha`. Expect exit 0, empty stderr, and a log of `resource apply workspace`, then
   `dependency apply alpha`, `resource apply alpha`, and `data apply alpha`. `step chain-json provision alpha --json`:
   every stdout line parses with `jq -c .`, and the last is `finished` with `status` `ok`.
2. **Seed.** `step seed provision alpha --stage resource --seed`. Expect exit 0 and a log of
   `resource apply workspace`, `resource apply alpha`, and `data apply alpha`.
3. **Refusals.**

   ```bash
   step both provision alpha --reset --destroy
   step seedless provision alpha --seed
   step untargeted provision alpha --destroy
   ```

   Each exits 1 with zero stdout bytes and an empty log. Their stderr says, in turn,
   `--reset and --destroy are mutually exclusive`, `--seed requires --stage resource`, and
   `--destroy requires --stage or --name`.
4. **Selection.** `step sorted provision beta alpha alpha` exits 0; the log holds the workspace line, then the three
   lines of `alpha`, then the three of `beta`, once each. `step nomatch provision 'zz*'` exits 0 with stdout
   `No environments matched: zz*` and an empty log.
5. **Missing.** `step typo provision typo` exits 1 with a stderr that names `winter ws init typo`, zero stdout bytes,
   and an empty log. `step partial provision alpha typo` exits 1; the log holds the lines of case 1, stdout ends
   with the opening line of `typo`, and stderr says that it does not exist.
6. **Preview.** `step preview provision alpha --dry-run` exits 0 with an empty log, and its last stdout line is
   `Commands run through sh -c with the caller's permissions; a working directory is where a command starts, not a limit on what it can reach.`
   `step preview-json provision alpha --dry-run --json` exits 0 with an empty log; every line parses, some have `type`
   `plan_handler`, and none is that sentence.
7. **Shared destroy.** `step destroy provision alpha beta --destroy --stage resource`. Expect exit 0, no prompt, a log
   of `resource destroy alpha` and `resource destroy beta` alone, and a stdout that says the workspace-scope handler was
   skipped and names `--name workspace.db`. `step destroy-json provision alpha beta --destroy --stage resource --json`
   has one `handler_warn`, with `notice` `shared_skipped`.
8. **Clean.** `step clean clean alpha`. Expect exit 0 and a log of `resource clean alpha` alone.
9. **Required service.** A handler that requires a service is declared for this case alone:

   ```bash
   cat >>"$ws/.winter/config.toml" <<EOF

   [[provision.data]]
   scope = "feature-environment"
   required_services = ["workspace/db"]
   apply = 'echo "data needs-service \$WINTER_ENV" >>$log'
   EOF
   step unchecked provision alpha --stage data
   step bypass provision alpha --stage data --no-service-check
   ```

   `unchecked` exits 1 with an empty log and says that no service provider is active, since the run configures none.
   `bypass` exits 0 with the log lines `data apply alpha` and `data needs-service alpha`, and its stdout says the
   services were not checked.

   Docker is built in, so a docker configuration that declares `db` in the workspace scope lets the same stage check it.
   The runs go against a recording stand-in for `docker`, put first on the `PATH` of these runs alone, that answers
   `compose ps` with a running, healthy `db`; the block stops unless `docker` resolves there to the stand-in. Each call
   leaves one file under `$tree/calls`, holding its arguments and the variables the provider sets. The docker
   configuration is removed again before the next case, so it starts no docker.

   ```bash
   mkdir -p "$tree/bin" "$tree/calls" "$tree/stub" || exit 1
   cat >"$tree/bin/docker" <<'STUB'
   #!/bin/sh
   # A recording stand-in for docker. Each call leaves one file under calls/, named so that they sort in call order,
   # holding its arguments and the variables a provider sets. Its answer is read from stub/<key>.out, .err, and .exit,
   # where <key> is compose-ps-<project>, compose-<subcommand> for any other compose call, containers-<service> for a
   # `ps` that filters on a service, ps for any other, logs-<container>, or restart.
   tree=$(dirname "$(dirname "$0")")
   key=$1
   test "$key" = compose && key=compose-$6
   test "$key" = compose-ps && key=compose-ps-$3
   last=; service=
   for word in "$@"; do
     last=$word
     case $word in label=com.docker.compose.service=*) service=${word#*=*=};; esac
   done
   case $key in
     ps) test -n "$service" && key=containers-$service;;
     logs) key=logs-$last;;
   esac
   call=$(mktemp "$tree/calls/$(date +%s%N).XXXXXX") || exit 97
   {
     printf 'argv:'; printf ' %s' "$@"; echo
     env | grep -E '^(COMPOSE_PROJECT_NAME|WSD_[A-Z0-9_]*|WINTER_[A-Z_]*)=' | sort
   } >"$call"
   test -f "$tree/stub/$key.out" && cat "$tree/stub/$key.out"
   test -f "$tree/stub/$key.err" && cat "$tree/stub/$key.err" >&2
   test -f "$tree/stub/$key.exit" && exit "$(cat "$tree/stub/$key.exit")"
   exit 0
   STUB
   chmod +x "$tree/bin/docker"
   docker_config=$ws/.winter/config/service-docker
   mkdir -p "$docker_config" && : >"$docker_config/workspace.yml"
   printf 'project_prefix = "scratch"\nworkspace_compose_file = "workspace.yml"\n\n[[service]]\nname = "db"\nscope = "workspace"\n' \
     >"$docker_config/config.toml"
   printf '%s\n' '{"Service":"db","Name":"scratch-workspace-db-1","ID":"c-db","State":"running","Health":"healthy"}' \
     >"$tree/stub/compose-ps-scratch-workspace.out"
   pin+=("PATH=$tree/bin:$(dirname "$git_bin"):/usr/bin:/bin")
   found=$("${pin[@]}" sh -c 'command -v docker')
   test "$found" = "$tree/bin/docker" || { printf 'docker resolves to %s, not the stand-in\n' "$found" >&2; exit 1; }
   step checked provision alpha --stage data
   step checked-json provision alpha --stage data --json
   unset 'pin[-1]'
   cat "$tree"/calls/* >"$evidence/checked.calls"
   rm -rf "$docker_config"
   cp "$tree/config.base" "$ws/.winter/config.toml"
   ```

   `checked` exits 0 with empty stderr and the log lines `data apply alpha` and `data needs-service alpha`, and its
   stdout says `services ready: workspace/db`. Every stdout line of `checked-json` parses; its `service_check` event has
   `status` `passed`, `satisfied` `["workspace/db"]`, and an empty `started`, and each `handler_result` has
   `service_check` `ok`. `checked.calls` holds only calls that record `COMPOSE_PROJECT_NAME=scratch-workspace`: `ps
   --all --no-trunc --filter label=com.docker.compose.project=scratch-workspace` project checks and `compose -p
   scratch-workspace -f $docker_config/workspace.yml ps --all --format json`, and no `up`, since `db` was found running.
10. **Interrupt.** Add a handler that blocks on a FIFO, start a run with job control on, so that it has a process group
    of its own with SIGINT at its default, and signal the group once the handler is waiting:

    ```bash
    mkfifo "$tree/block"
    cat >>"$ws/.winter/config.toml" <<EOF

    [[provision.dependency]]
    scope = "feature-environment"
    apply = 'echo "blocked \$WINTER_ENV" >>$log; : >$tree/ready; read line <$tree/block'
    EOF
    : >"$log"
    set -m
    (cd "$ws" && exec "${pin[@]}" "$binary" provision alpha beta --json </dev/null) \
      >"$evidence/interrupt.stdout" 2>"$evidence/interrupt.stderr" &
    job=$!
    set +m
    for _ in $(seq 100); do test -e "$tree/ready" && break; sleep 0.1; done
    if test -e "$tree/ready"; then kill -INT -- "-$job"; else kill -KILL -- "-$job"; echo 'never ready' >&2; fi
    wait "$job"; printf '%s\n' "$?" >"$evidence/interrupt.exit"
    cp "$log" "$evidence/interrupt.log"
    cp "$tree/config.base" "$ws/.winter/config.toml"
    ```

    Expect exit 1, `aborted` on stderr, and a log that ends with `blocked alpha`: nothing of the later stages or of
    `beta` ran. Every stdout line parses. The events of `alpha` end with the blocked handler's `handler_result`, then
    `finished` with `stop.kind` `interrupted`, and its `not_attempted` names the `resource` and `data` handlers. After
    them come `started` and `finished` for `beta`, with `not_attempted` naming each of its handlers, and nothing else.

**Success.** Every case has the stated exit, streams, and log. Keep the evidence under `$BLIZZARD_TMPDIR`; nothing
outside `$tree` is touched.

### `workspace:manual-dashboard`

Exercises `dashboard` on a real terminal through the built binary: the screens and keys of its footer, the quit keys
and an interrupt, the restored terminal, the escaped text and the unchanged window title, the tmux state of an
environment after `service up` and `service down`, the refusals at launch, a paste and a click, the freshness that
`context dashboard` states, the requests the session sends a collector, and the `[keybindings]` keys a legacy and a
kitty-capable terminal deliver. Use it when changing the session loop of `dashboard.rs`, its screens, keys, footer, or
notices, the keymap of `dashboard/keymap.rs` and `dashboard/keymap/`, `crates/cli/src/terminal.rs`, the panic hold, the
dashboard topic, or the session export of `crates/cli/src/trace.rs`. The unit tests drive the loop over a scripted
terminal; no automated tier runs the binary on a terminal of its own, since a child of the test harness keeps the
harness's controlling terminal. It needs tmux, `setsid`, bash, `perl`, and `jq` on Linux; step 10's kitty-capable
terminal also needs `kwin_wayland`, `Xwayland`, `wezterm-gui`, and `wezterm`.
Complete the feature environment's provision step before building there.

**Setup.** Create a fresh temporary directory outside any real workspace; verify that no ancestor holds
`.winter/config.toml`. Work only in a new `workspace/` beneath it, with a `.winter/config.toml` made for this run,
holding two environments, `alpha` and `beta`, a standalone, `lib`, and the tmux provider configured with one service of
the `project` scope. Set `evidence` to an existing directory outside any workspace, such as one under
`$BLIZZARD_TMPDIR`, and run the block below from the checkout after bootstrap, in one Bash shell without `set -e`, then
every step in that shell. The canonical `$BLIZZARD_TMPDIR` and every ancestor through `/` must pass the safety check;
there is no fallback. The remotes are local bare repositories, and the binary is started by its path, only inside
the workspace.

Every tmux server of the run is its own: `TMUX_TMPDIR` is inside `$base` and `TMUX` is unset in every shell, the pane's
included. The real terminal is the pane of session `d` of the server `drive`, started with no configuration file; it
runs bash with the fixture's environment, and the binary is started there by its path. `service up` and `service down`
are the built binary's, run from this shell; the provider starts its server `winter` in the same directory. That
server reads no configuration of the host, since `HOME` is the fixture's. Each observation comes from a server:
`send-keys` for keys and Ctrl chords, `resize-window`, `capture-pane -p` for the screen, `#{pane_title}` for the title,
`paste-buffer -p` for a bracketed paste, `send-keys -l` for an SGR mouse press and release, `#{mouse_any_flag}`,
`#{alternate_on}`, and `#{cursor_flag}` for the modes, and `stty -g` in the pane before and after each launch for echo
and the line discipline. A person may attach to `drive` with `tmux -L drive attach -t d` from a shell with the same
`TMUX_TMPDIR` to click and resize by hand; the recorded evidence is the flags and captures below.

The service's launch line runs `winter env alpha --resolve` with the provider's own `PATH`; where that finds no
`winter`, the pane reports it and the service's command does not start. This method judges only the session, which
exists either way; `winter` is never the built binary.

```bash
cargo build --workspace --locked || exit 1
B=$(realpath target/debug/winter-workspace)
git_bin=$(command -v git) tmux_bin=$(command -v tmux)
evidence=$(realpath "${evidence:?set the evidence directory}") || exit 1
safe() {
  local p=$1
  while :; do
    if test -e "$p/.git" || test -L "$p/.git" || test -e "$p/.winter/config.toml" || test -L "$p/.winter/config.toml" ||
       { test -f "$p/HEAD" && test -d "$p/objects" && test -d "$p/refs"; }; then
      printf 'Unsafe scratch ancestor: %s\n' "$p" >&2; return 1
    fi
    test "$p" = / && return 0
    p=$(dirname "$p")
  done
}
root=$(realpath "${BLIZZARD_TMPDIR:?set the lease scratch directory}") || exit 1
test -d "$root" && safe "$root" || exit 1
base=$(mktemp -d "$root/manual-dashboard.XXXXXX") || exit 1
ws=$base/workspace
mkdir -p "$base"/{home,cache,tmp,git-template,remotes,tmux} "$ws/.winter/config/service-tmux" || exit 1
unset TMUX
pin=(env -i "PATH=$(dirname "$git_bin"):$(dirname "$tmux_bin"):/usr/bin:/bin"
  "HOME=$base/home" "XDG_CONFIG_HOME=$base/home/.config" "XDG_CACHE_HOME=$base/cache" "TMPDIR=$base/tmp"
  "TMUX_TMPDIR=$base/tmux" SHELL=/bin/sh GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
  "GIT_TEMPLATE_DIR=$base/git-template" "GIT_CEILING_DIRECTORIES=$root" GIT_TERMINAL_PROMPT=0
  "GIT_AUTHOR_NAME=Fixture Author" GIT_AUTHOR_EMAIL=author@fixture.invalid
  "GIT_COMMITTER_NAME=Fixture Committer" GIT_COMMITTER_EMAIL=committer@fixture.invalid
  LC_ALL=C.UTF-8 LANG=C.UTF-8 OTEL_SDK_DISABLED=true)
g() { "${pin[@]}" "$git_bin" "$@"; }
t() { "${pin[@]}" "$tmux_bin" -L drive -f /dev/null "$@"; }
w() { "${pin[@]}" "$tmux_bin" -L winter "$@"; }
run() {
  local label=$1; shift
  (cd "$ws" && "${pin[@]}" "$B" "$@") >"$evidence/$label.stdout" 2>"$evidence/$label.stderr"
  printf '%s\n' "$?" >"$evidence/$label.exit"
}
# Waits, then keeps the pane's screen and flags under a label.
shot() {
  sleep "${2:-1}"
  t capture-pane -p -t d >"$evidence/screen-$1.txt"
  t display -p -t d 'title=#{pane_title} alternate=#{alternate_on} mouse=#{mouse_any_flag} cursor=#{cursor_flag}' \
    >"$evidence/flags-$1.txt"
}
# The screen without the refresh status at the end of its lines, which changes every second.
still() { sed -E 's/([0-9]+s|. refreshing…) *$//' "$evidence/screen-$1.txt"; }
same() { diff <(still "$1") <(still "$2") && echo same; }
# Starts the dashboard in the pane, with the redirection given second if any; its exit and the terminal modes around it go to files under the label.
launch() {
  shot "$1-before" 0
  t send-keys -t d -l "clear; stty -g >$(printf %q "$evidence/$1.stty-before"); $(printf %q "$B") dashboard ${2:-}; \
echo \$? >$(printf %q "$evidence/$1.exit"); stty -g >$(printf %q "$evidence/$1.stty-after")"
  t send-keys -t d Enter
  sleep 2
}
# After the dashboard ended: its exit, whether the modes are as before, and the pane.
ended() {
  sleep 1.5
  printf 'exit=%s\n' "$(cat "$evidence/$1.exit")"
  cmp "$evidence/$1.stty-before" "$evidence/$1.stty-after" && echo 'stty same'
  shot "$1-after" 0
  cat "$evidence/flags-$1-after.txt"
  grep -v '^ *$' "$evidence/screen-$1-after.txt" | tail -3
}
for name in api web lib; do
  g init -q -b main "$base/seed-$name" && printf 'fixture\n' >"$base/seed-$name/README" &&
    g -C "$base/seed-$name" add . && g -C "$base/seed-$name" commit -qm "seed $name" &&
    g clone -q --bare "$base/seed-$name" "$base/remotes/$name.git" || exit 1
done
cat >"$ws/.winter/config.toml" <<TOML
main_branch = "main"
service_prefix = "md"
adopt_extensions = "all"
[[project_repository]]
name = "api"
url = "$base/remotes/api.git"
[[project_repository]]
name = "web"
url = "$base/remotes/web.git"
[[standalone_repository]]
name = "lib"
url = "$base/remotes/lib.git"
path = "lib"
[[standalone_repository]]
name = "kit"
path = "kit"
[agent_model_overrides]
absent = "sonnet"
TOML
cat >"$ws/.winter/config.local.toml" <<'TOML'
[model_tiers.opus]
codex = "fixture-opus"
TOML
mkdir -p "$ws/kit/agents"
cat >"$ws/kit/winter-ext.toml" <<'TOML'
prefix = "kit"
agents_dir = "agents"
TOML
cat >"$ws/kit/agents/rev.md" <<'MD'
---
name: rev
description: Fixture reviewer
model: opus
---
Fixture body.
MD
cat >"$ws/.winter/config/service-tmux/config.toml" <<'TOML'
[[service]]
name = "ticker"
scope = "project"
target = "0.0"
log = "pane"
cmd = "sh -c 'while :; do date; sleep 5; done'"
TOML
g -C "$ws/kit" init -q -b main
g -C "$ws/kit" add .
g -C "$ws/kit" commit -qm "fixture kit"
cp "$ws/.winter/config.toml" "$base/config.good"
run init ws init && run init-alpha ws init alpha && run init-beta ws init beta
cat "$evidence"/init*.exit
cp "$ws/.winter/config.local.toml" "$base/local.good"
cp "$ws/.claude/agents/kit-rev.md" "$base/claude.staged" || exit 1
cat >"$ws/.winter/config.local.toml" <<'TOML'
[model_tiers.opus]
codex = "edited-opus"
TOML
run stage-edited ws init
test "$(cat "$evidence/stage-edited.exit")" = 0 || exit 1
cp "$ws/.codex/agents/kit-rev.toml" "$base/codex.staged" || exit 1
cp "$base/local.good" "$ws/.winter/config.local.toml"
cp "$base/claude.staged" "$ws/.claude/agents/kit-rev.md"
rm -f "$ws/.codex/agents/kit-rev.toml" "$ws/.opencode/agent/kit-rev.md"
g -C "$ws/lib" commit -q --allow-empty -m "$(printf 'esc \033]0;x\007 end')"
t new-session -d -s d -x 120 -y 36 \
  "$(printf '%q ' "${pin[@]}") TERM=tmux-256color PS1='\$ ' bash --norc --noprofile -i"
sleep 1
t send-keys -t d -l "cd $(printf %q "$ws")"
t send-keys -t d Enter
```

The three `ws init` runs exit 0, and `ws init alpha` and `ws init beta` each create the worktrees of `api` and `web`.

1. **Screens, keys, and the restored terminal.**

   ```bash
   snapshot_fresh() {
     (cd "$ws" && find . -printf '%y %p %l\n' | LC_ALL=C sort
      cd "$ws" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum
      cd "$ws" && find . -type f -printf '%p %i %s %T@ %C@\n' | LC_ALL=C sort)
   }
   snapshot_fresh >"$evidence/first-session.before"
   launch keys; shot 1-open 0
   t resize-window -t d -x 140 -y 40; shot 1-resized
   t send-keys -t d t; shot 1-t1; t send-keys -t d t; shot 1-t2; t send-keys -t d t; shot 1-t3
   t send-keys -t d t; shot 1-t4
   t send-keys -t d r; shot 1-r 0.3; shot 1-r-done 1.5
   t send-keys -t d L; shot 1-history; t send-keys -t d q; shot 1-history-q
   t send-keys -t d Enter; shot 1-repository; t send-keys -t d q; shot 1-repository-q
   t send-keys -t d Tab Enter; shot 1-environment; t send-keys -t d q; shot 1-environment-q
   t send-keys -t d M; shot 1-M; t send-keys -t d q; shot 1-M-q; same 1-environment-q 1-M-q
   t send-keys -t d q; ended keys
   snapshot_fresh >"$evidence/first-session.after"
   cmp "$evidence/first-session.before" "$evidence/first-session.after"
   launch redirected ">$(printf %q "$evidence/redirected.stdout")"; shot 1-redirected 0
   t send-keys -t d q; ended redirected; wc -c <"$evidence/redirected.stdout"
   ```

   The first-session snapshots must compare equal, including Git index hashes, inodes, and timestamps. The first
   snapshot precedes the very first dashboard launch, not a warmed-up session; retain both as evidence.

   `1-open` is the workspace screen: the header `Winter Dashboard`, the table of `workspace`, `lib`, and `kit`, the grid
   `Feature Repositories — auto→repos-as-columns` with `Alpha ○` and `Beta ○`, the legend, `Services  ○ alpha  ○ beta`,
   and on the last row the footer `r Refresh  L Log  t Cycle layout  M Agent matrix  q Quit`, with a countdown such as `28s` at the end
   of the legend. Its flags read `alternate=1 mouse=0 cursor=0`. `1-resized` is the same screen drawn 140 columns wide,
   the footer still on the last row. `t` names the layouts `repos-as-columns`, `repos-as-rows`, `list`, and then
   `auto→repos-as-columns` again. `r` refreshes at once: the countdown of `1-t4` is below `30s`, and `1-r` shows
   `refreshing…` while the refresh runs or `30s` once it has ended. `L` opens the failure history,
   `No errors captured in this session.` over the footer `q Back  c Clear  r Refresh`, and `q` comes back. Enter opens
   the repository screen of `workspace`, the table's first row, and Tab then Enter the environment screen
   `Alpha ○`, both over the footer `r Refresh  L Log  q Back`, and `q` comes back from each. `M` opens the agent view;
   its `q` returns to the same overview (`same`), and the next `q` quits. After `q` the dashboard ended: `exit=0`, `stty same`, `alternate=0` and `cursor=1`, and the last line of the
   pane is the prompt `$`. Started with stdout redirected, `1-redirected` is the workspace screen on the pane, `q`
   ends it the same way, and the redirected file holds 0 bytes.

2. **Quit keys and an interrupt.**

   ```bash
   launch ctrl-c; t send-keys -t d L; shot 2-history; t send-keys -t d C-c; ended ctrl-c
   launch ctrl-q; t send-keys -t d Tab Enter; shot 2-environment; t send-keys -t d C-q; ended ctrl-q
   launch sigint
   pid=$(pgrep -P "$(t display -p -t d '#{pane_pid}')" -f "^$B dashboard\$"); echo "pid=$pid"
   test -n "$pid" && kill -INT "$pid"; ended sigint
   ```

   `2-history` is the failure history and `2-environment` the environment screen. Ctrl+C and Ctrl+Q each end the
   dashboard from them with `exit=0`. `pid` is one process id, and `kill -INT` of it ends the dashboard with
   `exit=130`. Each ending reads `stty same`, `alternate=0` and `cursor=1`, and the prompt.

3. **Escaped text and the title.**

   ```bash
   launch title; shot 3-open
   grep -F 'esc ^[]0;x^G end' "$evidence/screen-3-open.txt"
   t send-keys -t d q; ended title
   cat "$evidence/flags-title-before.txt" "$evidence/flags-3-open.txt"
   ```

   The row of `lib` shows the latest commit as `esc ^[]0;x^G end`, and `grep` finds it. The `title=` of the three flag
   lines is the same: before the launch, while the commit is drawn, and after the quit.

4. **Service state.**

   ```bash
   launch services
   run up service up alpha; cat "$evidence/up.exit" "$evidence/up.stderr"; w list-sessions
   shot 4-up; t send-keys -t d r; shot 4-up-r 2
   run down service down alpha; cat "$evidence/down.exit" "$evidence/down.stderr"; w list-sessions
   shot 4-down; t send-keys -t d r; shot 4-down-r 2
   for f in 4-up 4-up-r 4-down 4-down-r; do echo "$f"; grep -e 'Alpha' -e '^Services' "$evidence/screen-$f.txt"; done
   t send-keys -t d q; ended services
   ```

   `service up alpha` exits 0, and stderr names the session `md-alpha`; `list-sessions` lists it. `4-up` still shows
   `Alpha ○` and `○ alpha`: the state is read at a refresh. After `r`, `4-up-r` shows `Alpha ●` in the grid and
   `● alpha` under Services. `service down alpha` exits 0, `md-alpha` is no longer listed, and after `r`, `4-down-r`
   shows `Alpha ○` and `○ alpha` again. The dashboard ends with `exit=0` and `stty same`.

5. **Refusals at launch.**

   ```bash
   printf '[[project_repository\n' >>"$ws/.winter/config.toml"
   launch malformed; ended malformed; grep -v '^ *$' "$evidence/screen-malformed-after.txt"
   cp "$base/config.good" "$ws/.winter/config.toml"
   (cd "$ws" && "${pin[@]}" setsid -w "$B" dashboard </dev/null) >"$evidence/setsid.stdout" 2>"$evidence/setsid.stderr"
   printf '%s\n' "$?" >"$evidence/setsid.exit"
   cat "$evidence/setsid.exit" "$evidence/setsid.stderr"; wc -c <"$evidence/setsid.stdout"
   ```

   The malformed configuration ends the launch with `exit=1`, `stty same`, `alternate=0` and `cursor=1`, and the pane
   holds the configuration error, naming `.winter/config.toml` and its TOML parse error, and the prompt, with nothing of
   the dashboard drawn. `setsid -w` exits 1, with stderr `error: the dashboard needs a terminal` and 0 bytes on stdout.

6. **A paste and a click.**

   ```bash
   launch input; shot 6-open
   t set-buffer -b input q; t paste-buffer -p -d -b input -t d; shot 6-paste; same 6-open 6-paste
   t send-keys -t d -l "$(printf '\033[<0;10;5M\033[<0;10;5m')"; shot 6-click; same 6-paste 6-click
   cat "$evidence"/flags-6-*.txt
   t send-keys -t d q; ended input
   ```

   The pasted `q` does not quit, and both `same` lines print: the paste and the click change nothing. Every flag line
   reads `mouse=0`: mouse reporting is never on, so a click by hand is never reported either. The `q` typed afterwards
   ends the dashboard with `exit=0`.

7. **Freshness, and the topic.**

   ```bash
   launch fresh
   run gamma ws init gamma; cat "$evidence/gamma.exit"
   shot 7-gamma; t send-keys -t d r; shot 7-gamma-r 2
   grep -c Gamma "$evidence/screen-7-gamma.txt" "$evidence/screen-7-gamma-r.txt"
   printf '[[project_repository\n' >>"$ws/.winter/config.toml"
   t send-keys -t d r; shot 7-broken-r 2; shot 7-broken-later 6
   cp "$base/config.good" "$ws/.winter/config.toml"
   t send-keys -t d L; shot 7-history; t send-keys -t d q; t send-keys -t d q; ended fresh
   run topic context dashboard; cat "$evidence/topic.exit"; sed -n '/^## Freshness/,$p' "$evidence/topic.stdout"
   ```

   `ws init gamma` exits 0. `Gamma` is absent from `7-gamma` and present in `7-gamma-r`: the new environment appears at
   the refresh. With the configuration broken, `7-broken-r` shows a notice at the bottom right, headed `config error`,
   with the parse error, over the footer, which stays on the last row; the grid still shows `Gamma` from the last good
   configuration. In `7-broken-later` the notice is gone. The failure history lists the failure of
   `WorkspaceScreen.refresh(config)`. The dashboard ends with `exit=0`. `context dashboard` exits 0, and its Freshness
   section agrees with what the steps showed: the refresh every 30 seconds and at once on `r`, environments created
   taking effect at the next refresh, a configuration that a refresh cannot load leaving the last good in use and
   recorded in the failure history, and one that cannot be loaded at launch ending the command. It claims nothing the
   run contradicted.

8. **Agent view.** Setup stages generated copies outside the workspace, with the corresponding mapping held fixed.
   Claude begins in sync; Codex and OpenCode are missing. After the local mapping edit, install the staged Codex copy,
   generated using that edited mapping. Require the stated states from `agents --json`; do not fabricate rendered copies.
   Record snapshots outside the workspace around each observation. Edits between snapshots are intentional.

   ```bash
   agent_snapshot() {
     (cd "$ws" && find . -printf '%y %p %l\n' | LC_ALL=C sort
      cd "$ws" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum
      cd "$ws" && find . -type f -printf '%p %i %s %T@ %C@\n' | LC_ALL=C sort)
   }
   copy="$ws/.claude/agents/kit-rev.md"
   test -f "$copy" && test ! -L "$copy" || echo 'FAIL: staged Claude copy missing'
   run agents-before agents; run agents-before-json agents --json
   jq -e '
     [.agents[] | select(.extension == "kit" and .agent == "rev") |
       {key: .harness, value: .on_disk}] | from_entries ==
       {"claude": "in_sync", "codex": "missing", "opencode": "missing"}
   ' "$evidence/agents-before-json.stdout"
   t resize-window -t d -x 260 -y 60
   agent_snapshot >"$evidence/agent-open.before"
   launch agent; t send-keys -t d M; shot agent-open 2
   agent_snapshot >"$evidence/agent-open.after"
   cmp "$evidence/agent-open.before" "$evidence/agent-open.after"
   t resize-window -t d -x 80 -y 24; shot agent-narrow
   t resize-window -t d -x 260 -y 60
   cat >"$ws/.winter/config.local.toml" <<'TOML'
   [model_tiers.opus]
   codex = "edited-opus"
   TOML
   cp "$base/codex.staged" "$ws/.codex/agents/kit-rev.toml"
   run agents-edited agents; run agents-edited-json agents --json
   jq -e '
     [.agents[] | select(.extension == "kit" and .agent == "rev") |
       {key: .harness, value: .on_disk}] | from_entries ==
       {"claude": "in_sync", "codex": "in_sync", "opencode": "missing"}
   ' "$evidence/agents-edited-json.stdout"
   agent_snapshot >"$evidence/agent-refresh.before"
   t send-keys -t d r; shot agent-refresh 2
   agent_snapshot >"$evidence/agent-refresh.after"
   cmp "$evidence/agent-refresh.before" "$evidence/agent-refresh.after"
   agent_snapshot >"$evidence/agent-reopen.before"
   t send-keys -t d q M; shot agent-reopen 2
   agent_snapshot >"$evidence/agent-reopen.after"
   cmp "$evidence/agent-reopen.before" "$evidence/agent-reopen.after"
   printf '[[project_repository\n' >>"$ws/.winter/config.toml"
   agent_snapshot >"$evidence/agent-error.before"
   t send-keys -t d r; shot agent-error 2
   agent_snapshot >"$evidence/agent-error.after"
   cmp "$evidence/agent-error.before" "$evidence/agent-error.after"
   agent_snapshot >"$evidence/agent-error-repeat.before"
   t send-keys -t d r; shot agent-error-repeat 2
   agent_snapshot >"$evidence/agent-error-repeat.after"
   cmp "$evidence/agent-error-repeat.before" "$evidence/agent-error-repeat.after"
   cp "$base/config.good" "$ws/.winter/config.toml"
   agent_snapshot >"$evidence/agent-repaired.before"
   t send-keys -t d r; shot agent-repaired 2
   shot agent-repaired-later 6
   agent_snapshot >"$evidence/agent-repaired.after"
   cmp "$evidence/agent-repaired.before" "$evidence/agent-repaired.after"
   t send-keys -t d q L; shot agent-history
   t send-keys -t d q M; shot agent-recovered 2
   t send-keys -t d q q; ended agent
   cp "$base/local.good" "$ws/.winter/config.local.toml"
   rm -f "$ws/.codex/agents/kit-rev.toml"
   run agent-topic context dashboard
   grep -i -e 'agent matrix' -e 'agent view' "$evidence/agent-topic.stdout"
   t resize-window -t d -x 140 -y 40
   ```

   Compare `agents-before` and `agent-open` table by table: code defaults, global overrides, effective matrix,
   missing copies, unmatched `absent`, and the five legend labels agree, including local `fixture-opus` provenance;
   the staged Claude copy is not missing or stale. Check `agents-before-json` for the copy state. The wide capture
   exposes all columns; the narrow capture clips at the right without corrupting the frame.
   The edited command, refresh, and reopen agree on
   `edited-opus` and the now in-sync Codex copy without `[missing]`; OpenCode remains missing.
   Both malformed refreshes show `config error` while retaining those tables; the history names
   `AgentMatrixScreen.open`. Repair and `r` in the same view clear the error lines in the body and reproduce the edited
   tables; the existing notice may remain briefly, but is gone in `agent-repaired-later`. Reopening agrees. The
   dashboard topic explains that `M` opens the agent view. All snapshot comparisons
   pass, and both `q` keys restore the terminal with exit 0.

   **Focus and viewport.** Capture styles as well as text: the focused cursor row is reversed. Each snapshot pair
   surrounds observations only; the local configuration edits between pairs are intentional.

   ```bash
   styled() { shot "$1" "${2:-1}"; t capture-pane -e -p -t d >"$evidence/styled-$1.txt"; }
   t resize-window -t d -x 260 -y 60
   launch agent-nav
   agent_snapshot >"$evidence/nav.before"
   t send-keys -t d M; styled nav-open 2
   t send-keys -t d l Right C-NPage; styled nav-fit
   same nav-open nav-fit
   t send-keys -t d BTab; styled nav-body
   t send-keys -t d Tab; styled nav-code
   t send-keys -t d Tab; styled nav-global
   t send-keys -t d Tab; styled nav-effective
   t send-keys -t d Tab; styled nav-wrap
   t send-keys -t d BTab; styled nav-reverse
   t send-keys -t d BTab BTab C-End j; styled nav-cross-global
   t send-keys -t d C-End j; styled nav-cross-effective
   t send-keys -t d k; styled nav-cross-back
   t send-keys -t d C-Home j; styled nav-selected
   t send-keys -t d r; styled nav-retained 2
   t resize-window -t d -x 80 -y 24
   styled nav-narrow
   t send-keys -t d l; styled nav-one-column
   t send-keys -t d Right; styled nav-two-columns
   t send-keys -t d C-NPage; styled nav-page-right
   t send-keys -t d End; styled nav-right
   t send-keys -t d Home; styled nav-left
   t resize-window -t d -x 80 -y 10
   t send-keys -t d BTab BTab End; styled nav-body-end
   t send-keys -t d Tab; styled nav-reveal
   agent_snapshot >"$evidence/nav.after"
   cmp "$evidence/nav.before" "$evidence/nav.after"
   t resize-window -t d -x 260 -y 60
   cat >>"$ws/.winter/config.local.toml" <<'TOML'
   [model_tiers.zeta]
   codex = "zeta-model"
   TOML
   agent_snapshot >"$evidence/nav-zeta.before"
   t send-keys -t d Tab r; styled nav-zeta-load 2
   t send-keys -t d C-End; styled nav-zeta-selected
   agent_snapshot >"$evidence/nav-zeta.after"
   cmp "$evidence/nav-zeta.before" "$evidence/nav-zeta.after"
   cp "$base/local.good" "$ws/.winter/config.local.toml"
   agent_snapshot >"$evidence/nav-clamp.before"
   t send-keys -t d r; styled nav-clamp 2
   agent_snapshot >"$evidence/nav-clamp.after"
   cmp "$evidence/nav-clamp.before" "$evidence/nav-clamp.after"
   t send-keys -t d q
   printf '[[project_repository\n' >>"$ws/.winter/config.toml"
   agent_snapshot >"$evidence/nav-first-error.before"
   t send-keys -t d M; styled nav-first-error 2
   agent_snapshot >"$evidence/nav-first-error.after"
   cmp "$evidence/nav-first-error.before" "$evidence/nav-first-error.after"
   cp "$base/config.good" "$ws/.winter/config.toml"
   agent_snapshot >"$evidence/nav-first-recovery.before"
   t send-keys -t d r; styled nav-first-recovery 2
   agent_snapshot >"$evidence/nav-first-recovery.after"
   cmp "$evidence/nav-first-recovery.before" "$evidence/nav-first-recovery.after"
   t send-keys -t d q q; ended agent-nav
   t resize-window -t d -x 140 -y 40
   ```

   On the wide frame, the initial reversed row is the first code default. Tab cycles body, code, global, effective,
   body; BackTab reverses the chain. From the last code row `j` selects the first global row; from the last global row
   `j` selects the first effective row, and `k` returns to the last global row. Refresh retains the selected second
   global row. On the wide frame, `l`, Right, and Ctrl+PageDown leave the fitting table unchanged (`same`). In the
   narrow frame, `l` and Right each move one column, Ctrl+PageDown moves a frame width, End reveals the right edge, and
   Home returns to the left edge. At 80 by 10, body End reveals the unmatched override and Tab reveals the focused
   table. With `zeta` selected, removing it and
   refreshing leaves focus on global overrides and selects its new last row. A failed first load has no selected table;
   after repair and refresh the first code-default row is selected. Every snapshot comparison passes, and `ended`
   reports exit 0 and restored terminal modes. Retain commands, outputs, styled captures, and comparisons.

   **Agent init and quitting.** Run after the read-only checks. Use the scratch `api` project and the single `kit`
   agent. Remove its generated copies and give `api` a setup command that reads stdin, prints to both streams and
   sleeps for 20 seconds. The two `exec`s keep the recorded PID through the sleep.

   ```bash
   rm -f "$ws/.claude/agents/kit-rev.md" "$ws/.codex/agents/kit-rev.toml" "$ws/.opencode/agent/kit-rev.md"
   cat >"$base/probe" <<'SH'
   if IFS= read -r line; then exit 1; fi
   echo PROBE-OUT
   echo PROBE-ERR >&2
   echo "$$ $GIT_TERMINAL_PROMPT" >"$0.pid"
   exec sleep 20
   SH
   sed -i "/^name = \"api\"/a cmd = ['exec sh $base/probe']" "$ws/.winter/config.toml"
   t resize-window -t d -x 260 -y 60
   run missing agents
   launch complete
   t send-keys -t d M; shot missing
   ```

   Compare `screen-missing.txt` with `missing.stdout`: all three tables and the legend agree, and each of the three
   `rev` cells shows `[missing]`. Watch the pane throughout the next run.

   ```bash
   t send-keys -t d i; styled running .5
   t send-keys -t d j; styled moved .4
   read -r pid prompt <"$base/probe.pid"
   ps -p "$pid" -o pid,etimes,args
   for n in {1..120}; do test -d "/proc/$pid" || break; sleep .2; done
   shot done .4
   t send-keys -t d q q; ended complete
   ```

   `Running winter ws init…` appears. Neither a prompt nor either `PROBE-` line appears. The screen stays drawn;
   the reversed row moves from fable to opus while `sleep 20` runs. `winter ws init complete` appears and the
   reloaded matrix has no missing markers. Exit is 0 with the terminal restored.

   ```bash
   leave() {
     rm -f "$base/probe.pid"
     launch "$1"
     t send-keys -t d M; shot "$1-open"
     t send-keys -t d i; shot "$1-run"
     read -r pid prompt <"$base/probe.pid" || return 1
     t send-keys -t d q q; shot "$1-wait" .3
     cat "$evidence/flags-$1-wait.txt"
     stty -g -F "$(t display -p -t d '#{pane_tty}')" | cmp - "$evidence/$1.stty-before" && echo restored
     test ! -e "$evidence/$1.exit" && ps -p "$pid" -o pid,etimes,args
   }
   leave silent
   for n in {1..50}; do test -e "$evidence/silent.exit" && break; sleep .5; done
   ended silent
   ```

   Both `leave` calls must show `alternate=0`, `cursor=1`, `restored` and a live `sleep 20` before the binary
   exits. In `silent`, the shell prompt returns only when setup finishes, with exit 0 and no output about the run.

   Run `leave interrupt` by itself. While the sleep is still live and the terminal restored, type Ctrl+C in the
   pane (`t send-keys -t d C-c` from the driving shell). This is a manual terminal action only; never send it from
   an automated test. Immediately run `ended interrupt` and `ps -p "$pid" -o pid,etimes,args`. Require exit 130,
   `stty same`, normal screen and cursor, and no process row well before the 20 seconds elapse. Retain the wait
   and exit observations. Restore the fixture with `cp "$base/config.good" "$ws/.winter/config.toml"` and
   `t resize-window -t d -x 140 -y 40`.

9. **Session tracing.**

   ```bash
   cat >"$base/collector.pl" <<'PL'
   use strict;
   use warnings;
   use IO::Socket::INET;
   use Time::HiRes qw(time);
   my ($mode, $out) = @ARGV;
   $SIG{CHLD} = 'IGNORE';
   my $server = IO::Socket::INET->new(LocalAddr => '127.0.0.1:0', Listen => 5) or die "listen: $!";
   sub save { my ($name, $how, $text) = @_; open my $file, $how, "$out/$name" or die; binmode $file; print $file $text; }
   save('port', '>', $server->sockport);
   my $count = 0;
   while (my $client = $server->accept) {
     $count++;
     if (fork) { close $client; next }
     my ($path, $length, $body) = ('', 0, '');
     while (my $line = <$client>) {
       $path = $1 if $line =~ /^POST (\S+)/;
       $length = $1 if $line =~ /^content-length:\s*(\d+)/i;
       last if $line eq "\r\n";
     }
     read $client, $body, $length;
     save("body-$count", '>', $body);
     save('requests.log', '>>', sprintf("%.3f %s %d\n", time, $path, length $body));
     # Holds the request unanswered until the client gives it up, so no handler outlives the run.
     if ($mode eq 'hang') { 1 while sysread $client, my $rest, 4096 }
     else { print $client "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n" }
     exit;
   }
   PL
   cp crates/cli/tests/data/trust-root.pem "$base/trust-root.pem"
   collect() {
     mkdir -p "$evidence/$1"; rm -f "$evidence/$1"/*
     perl "$base/collector.pl" "$1" "$evidence/$1" & collector=$!
     sleep 1
   }
   traced() {
     t send-keys -t d -l "clear; stty -g >$(printf %q "$evidence/$1.stty-before"); OTEL_SDK_DISABLED=false \
   WINTER_OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:$(cat "$evidence/$1/port") \
   SSL_CERT_FILE=$(printf %q "$base/trust-root.pem") $(printf %q "$B") dashboard; \
   echo \$? >$(printf %q "$evidence/$1.exit"); date +%s.%N >$(printf %q "$evidence/$1.ended"); \
   stty -g >$(printf %q "$evidence/$1.stty-after")"
     t send-keys -t d Enter
   }
   collect ok; traced ok; date +%s.%N >"$evidence/ok.launched"
   sleep 12; date +%s.%N >"$evidence/ok.r"; t send-keys -t d r
   sleep 7; t send-keys -t d M; shot trace-agent 7
   t send-keys -t d r; shot trace-agent-r 7
   date +%s.%N >"$evidence/ok.q"; t send-keys -t d q q; ended ok
   kill "$collector"; wait "$collector"; cat "$evidence/ok/requests.log"; cat "$evidence"/ok.{launched,r,q,ended}
   grep -a -c 'dashboard refresh workspace' "$evidence"/ok/body-*
   grep -a -c 'dashboard load agent matrix' "$evidence"/ok/body-*
   # A span's name in the request: field 5, its length 16, the text. An attribute that holds the same text differs.
   grep -a -c -F $'*\020winter dashboard' "$evidence"/ok/body-*
   collect hang; traced hang; sleep 7; date +%s.%N >"$evidence/hang.q"; t send-keys -t d q; ended hang
   cat "$evidence"/hang.{q,ended}; cat "$evidence/hang/requests.log"; kill "$collector"; wait
   ```

   In the `ok` run every request is a `POST` of `/v1/traces`. The first arrives about 5 s after the launch and its body
   holds `dashboard refresh workspace`. No request arrives after it until about 5 s or less after `r`, when one does.
   The last arrives at `q`. The last `grep` finds the command span, named `winter dashboard`, in the last body alone:
   it prints 1 for that body and 0 for every other. No two requests are at the same instant and no body repeats another.
   The agent open and refresh each emit a `dashboard load agent matrix` root, without another workspace refresh caused
   by opening the view; inspect request bodies and their timing for both. The two `q` keys return then quit.
   The run ends with `exit=0` and `stty same`. In the `hang` run the collector never answers, and `hang.ended` is less
   than one second after `hang.q`, with `exit=0` and `stty same`.

10. **Keymap, in a legacy and a kitty-capable terminal.** The legacy terminal is the tmux pane. The fixture's shared
    configuration gets four bindings; its local file holds no `[keybindings]`, so these apply.

    ```bash
    cp "$base/config.good" "$ws/.winter/config.toml"
    cat >>"$ws/.winter/config.toml" <<'TOML'
    [keybindings.bindings]
    "workspace.open_log" = "<leader>l"
    "workspace.refresh" = "<S-A-r>"
    "workspace.cycle_layout" = "<C-i>"
    "nope" = "y"
    TOML
    t resize-window -t d -x 140 -y 40
    launch keymap-legacy; shot 10-legacy-open 0
    t send-keys -t d -l '\'; t send-keys -t d l; shot 10-legacy-log
    t send-keys -t d q; shot 10-legacy-log-q
    shot 10-legacy-idle 4; t send-keys -t d M-R; shot 10-legacy-refresh 0.3
    shot 10-legacy-before-tab; t send-keys -t d C-i; shot 10-legacy-ctrl-i
    t send-keys -t d Enter; shot 10-legacy-enter; t send-keys -t d q; shot 10-legacy-enter-q
    t send-keys -t d C-c; ended keymap-legacy
    ```

    The kitty-capable terminal is `wezterm-gui` on an X display this step starts itself, from a private compositor. Every
    process of it starts under `env -i` with the fixture's environment, so none sees the host's display or runtime
    directory. The display number comes only from that `Xwayland`'s `-displayfd`. The display admits only a client that
    holds the cookie made for this run under `$base`, so no other user of the host can send it keys; unless it has
    refused a client without the cookie, nothing further starts. `Xwayland` keeps its socket and lock under `/tmp` and
    removes them when it stops. The keys are
    real X key events, sent to that display through XTEST, which `wezterm-gui` encodes itself; the launch line alone is
    typed as text.

    ```bash
    xdg=$base/xdg; mkdir -m 700 "$xdg"
    kpin=("${pin[@]}" "XDG_RUNTIME_DIR=$xdg")
    kwin= xwayland= wez= disp= refused=
    # An authority file of one entry, for any host and display.
    (umask 077 && perl -e '
      open my $in, "<:raw", "/dev/urandom" or die; read($in, my $cookie, 16) == 16 or die;
      print pack("n n/a* n/a* n/a* n/a*", 0xffff, "", "", "MIT-MAGIC-COOKIE-1", $cookie)' >"$base/xauth")
    cat >"$base/wezterm.lua" <<'LUA'
    return {
      enable_wayland = false,
      enable_kitty_keyboard = true,
      initial_cols = 140,
      initial_rows = 40,
      check_for_updates = false,
      window_close_confirmation = 'NeverPrompt',
    }
    LUA
    cat >"$base/xkeys.pl" <<'PL'
    use strict;
    use warnings;
    use IO::Socket::UNIX;
    my ($display, $authority, @chords) = @ARGV;
    # The cookie is the last 16 bytes of the authority file; a file without one authorizes nothing.
    open my $file, '<:raw', $authority or die "authority: $!\n";
    my $entry = do { local $/; <$file> } // '';
    my @auth = length $entry < 16 ? ('', '') : ('MIT-MAGIC-COOKIE-1', substr($entry, -16));
    my $x = IO::Socket::UNIX->new(Peer => "/tmp/.X11-unix/X$display") or die "no display $display: $!\n";
    sub take {
      my ($n) = @_;
      my $data = '';
      while (length $data < $n) { sysread($x, $data, $n - length $data, length $data) or die "display closed\n" }
      return $data;
    }
    sub reply {
      my $head = take(32);
      # Events, such as the MappingNotify every client gets, precede a reply: type 0 is an error, 1 a reply.
      $head = take(32) while ord($head) > 1;
      die "X error " . ord(substr $head, 1) . "\n" unless ord($head) == 1;
      return $head . take(4 * unpack('x4 V', $head));
    }
    # The connection setup, each of the authorization's two strings padded to four bytes.
    syswrite $x, pack('a x v v v v x2', 'l', 11, 0, map { length } @auth)
      . join('', map { $_ . "\0" x (-length($_) % 4) } @auth);
    my $setup = take(8);
    die "display refused the connection\n" unless ord($setup) == 1;
    $setup = take(4 * unpack('x6 v', $setup));
    my ($vendor, $formats, $min, $max) = unpack('x16 v x3 C x4 C C', $setup);
    my $root = unpack('V', substr $setup, 32 + ($vendor + 3 & ~3) + 8 * $formats, 4);
    syswrite $x, pack('C x v v x2 a8', 98, 4, 5, 'XTEST');
    my ($present, $xtest) = unpack('x8 C C', reply());
    die "no XTEST\n" unless $present;
    syswrite $x, pack('C x v C C x2', 101, 2, $min, $max - $min + 1);
    my $map = reply();
    my $per = ord substr $map, 1;
    my @syms = unpack('x32 V*', $map);
    my %keycode;
    $keycode{ $syms[ ($_ - $min) * $per ] } //= $_ for $min .. $max;
    # A key event, or with type 6 an absolute pointer motion.
    sub fake {
      my ($type, $detail, $at) = @_;
      syswrite $x, pack('C C v C C x2 V V x8 v v x8', $xtest, 2, 9, $type, $detail, 0, $root, $at // 0, $at // 0);
    }
    my %named = (Control_L => 0xffe3, Alt_L => 0xffe9, Shift_L => 0xffe1, backslash => 0x5c, Return => 0xff0d);
    # With no window manager, the keyboard follows the pointer.
    fake(6, 0, 100);
    for my $chord (@chords) {
      my @codes = map { $keycode{ $named{$_} // ord } // die "unknown key $_\n" } split /\+/, $chord;
      fake(2, $_) for @codes;
      fake(3, $_) for reverse @codes;
      # A round trip, so an error in the events is read before the next chord.
      syswrite $x, pack('C x v', 43, 1);
      reply();
      select undef, undef, undef, 0.3;
    }
    PL
    wz() {
      "${kpin[@]}" "WEZTERM_UNIX_SOCKET=$xdg/wezterm/gui-sock-$wez" \
        wezterm --config-file "$base/wezterm.lua" cli --no-auto-start "$@"
    }
    key() { [[ $disp =~ ^[0-9]+$ ]] && "${pin[@]}" perl "$base/xkeys.pl" "$disp" "$base/xauth" "$@"; }
    kshot() { sleep "${2:-1}"; wz get-text --pane-id 0 >"$evidence/screen-$1.txt"; }
    "${kpin[@]}" kwin_wayland --virtual --no-lockscreen --socket wayland-manual >"$evidence/10-kwin.log" 2>&1 & kwin=$!
    for i in $(seq 50); do test -S "$xdg/wayland-manual" && break; sleep 0.2; done
    "${kpin[@]}" WAYLAND_DISPLAY=wayland-manual Xwayland -auth "$base/xauth" -displayfd 3 \
      3>"$evidence/10-display" >"$evidence/10-xwayland.log" 2>&1 & xwayland=$!
    for i in $(seq 50); do test -s "$evidence/10-display" && break; sleep 0.2; done
    disp=$(cat "$evidence/10-display")
    [[ $disp =~ ^[0-9]+$ ]] && refused=$("${pin[@]}" perl "$base/xkeys.pl" "$disp" /dev/null 2>&1)
    printf '%s\n' "$refused" >"$evidence/10-no-cookie"
    if [[ $refused == 'display refused the connection' ]]; then
      "${kpin[@]}" "DISPLAY=:$disp" "XAUTHORITY=$base/xauth" wezterm-gui --config-file "$base/wezterm.lua" start --always-new-process \
        --cwd "$ws" -- bash --norc --noprofile -i >"$evidence/10-wezterm.log" 2>&1 & wez=$!
      for i in $(seq 50); do wz list >/dev/null 2>&1 && break; sleep 0.2; done
    else
      echo 'FAIL: no private display that refuses a client without the cookie'
    fi
    printf 'kwin=%s xwayland=%s wezterm=%s display=%s\n' "$kwin" "$xwayland" "$wez" "$disp" | tee "$evidence/10-processes"
    ```

    `10-no-cookie` reads `display refused the connection`, and `10-processes` names three process ids and a display
    number. Then, only if it does:

    ```bash
    out=$evidence/keymap-kitty
    wz send-text --pane-id 0 --no-paste "PS1='\\\$ '; cd $(printf %q "$ws") && { clear; stty -g >$(printf %q "$out.stty-before"); \
    $(printf %q "$B") dashboard; echo \$? >$(printf %q "$out.exit"); stty -g >$(printf %q "$out.stty-after"); }"$'\r'
    kshot 10-kitty-open 2
    key backslash l; kshot 10-kitty-log
    key q; kshot 10-kitty-log-q
    kshot 10-kitty-idle 4; key Alt_L+Shift_L+r; kshot 10-kitty-refresh 0
    kshot 10-kitty-before-ctrl-i; key Control_L+i; kshot 10-kitty-ctrl-i
    key Control_L+c; sleep 1.5
    printf 'exit=%s\n' "$(cat "$out.exit")"
    cmp "$out.stty-before" "$out.stty-after" && echo 'stty same'
    kshot 10-kitty-after 0; grep -v '^ *$' "$evidence/screen-10-kitty-after.txt" | tail -3
    cp "$base/config.good" "$ws/.winter/config.toml"
    ```

    In both terminals, `…-open` shows a notice titled `keybindings` that names `nope`. `\` then `l` opens the failure
    history in `…-log`, and `q` returns to the workspace screen in `…-log-q`. Alt+Shift+R refreshes: the countdown of
    `…-idle` is below `30s`, and `…-refresh` shows `refreshing…` or `30s`. Ctrl+C ends the dashboard with `exit=0`,
    `stty same`, and the prompt on the last line; in tmux the flags also read `alternate=0` and `cursor=1`.

    In the kitty-capable terminal, Ctrl+I changes the grid title from `auto→repos-as-columns` to `repos-as-columns`; this
    also shows that the binary pushed the kitty flag, since `wezterm-gui` encodes Ctrl+I apart from Tab only after that
    push. In the legacy terminal, Ctrl+I arrives as Tab: `10-legacy-ctrl-i` keeps the title `auto→repos-as-columns`, and
    the Enter that follows opens the environment screen `Alpha ○` rather than a repository screen, since the focus moved
    to the grid; `q` comes back. `context dashboard`, as step 7 printed it into `topic.stdout`, has a Keybindings section
    that claims nothing the run contradicted.

**Success.** Every step ends as stated. In the same shell, `w kill-server` and `t kill-server` end the run's servers;
"no server running" is acceptable for `w`, whose server exits with its last session. Step 10's terminal is stopped by
`for p in $wez $xwayland $kwin; do kill "$p"; wait "$p"; done`, and
`for p in $wez $xwayland $kwin; do kill -0 "$p" 2>/dev/null && echo "still running: $p"; done` prints nothing. No
process of the run remains: `pgrep -af "$base"` finds none. Nothing outside `$base` changed but `$evidence`, and no other tmux server of the host
was reached. Keep each step's commands, exits, captures, and flags under `$evidence`, then remove only the exact fresh
directory: `cd "$root"`, then
`case "$base" in "$root"/manual-dashboard.*) rm -rf -- "$base";; *) echo 'Refusing cleanup';; esac`.

## Tools

| Tool             | Use                                                                                                                |
| ---------------- | ------------------------------------------------------------------------------------------------------------------ |
| `tool:format`    | `cargo dev fmt` — rewrites formatting; run before the slice gate when its `fmt` step fails.                        |
| `tool:keep-tree` | `WINTER_TEST_KEEP=1` on any test command — keeps the isolated tree and prints its path.                            |
| `tool:record`    | `cargo dev record` — records a scenario with the reference tool; [scenarios.md](./scenarios.md) says when and how. |
