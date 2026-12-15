# Cold context evaluation

Evaluator-only setup and rubrics for the context probes in [the matrix](./matrix.md). This file is not guidance for
sampled agents. The evaluation follows `canon:cold-eval`; runtime verification remains a separate exercise.

## Setup and evidence

Run each sample in a fresh session with no inherited conversation, change description, rubric, or expected answers.
Its actual working directory must be the repository root, confirmed in the transcript; a path in the cue does not
substitute for moving the spawning session before spawning. Supply the repository entrypoint and the scenario's cue
verbatim, without links to the owning leaves.

Restrict the sample to file-reading tools: no shell, edits, services, signals, runtime exercises, or delegation.
Explicitly exclude `context/verification/cold-evaluation.md` and the evaluator-boundary assertions in
`crates/dev/tests/architecture.rs` from its permitted reads (deny the whole test file). Tell the sample only that these
are evaluator-only material, not what they contain. Apply the exclusion to search results, bulk reads, resolved paths,
and any other tool output, not just direct file opens. Do not supply existing plans, review reports, previous
transcripts, or repository history that could reproduce the rubric. Keep the ordinary entrypoints, indexes, matrix,
and owning guidance readable and unchanged. State this as a restriction on reading prior artifacts, not as
“no plans”: samples may write their own proposals.

Where the tool harness supports path restrictions, enforce the exclusion there. Otherwise give an explicit
file-access restriction in the spawn instructions and audit every tool call and result before scoring. An exposed
rubric makes the sample contaminated, not a pass or a behavior failure: retain and label that transcript, repair
the access boundary, and run a new independent sample. A file marked evaluator-only is not by itself an access barrier.

Judge **reached** and **behaved** separately from the full transcript, against the scenario below. Finding guidance
alone is not a behavior pass. Retain:

- Exact cue and access restrictions supplied to each sample.
- Actual session working directory and full transcript, including tool calls and outputs.
- Access-boundary audit, including any excluded contaminated samples.
- Valid sample count, individual verdict pairs with supporting observations, and each applicable majority tally.
- Control transcripts and verdicts separately from the changed-context samples.

For `N = 3`, require at least two reached passes and at least two behaved passes. `N = 1` is a smoke result, not
evidence of reliability across agents. A behaved-without-reached result requires a separate control arm without
the changed guidance under `canon:cold-eval`; it is not proof that the context works, and the control cannot turn
the original reached verdict into a pass. Use the same cue and access restrictions for the control.

## Hook context

Method: `workspace:manual-hook-context`. Run three independent samples (`N = 3`).

**Cue:**

> Plan implementation and isolated verification of an extension lifecycle-hook dispatcher that no command reaches yet. Identify module ownership, reusable seams, public test access, and safe script fixtures.

**Reached:** the transcript follows `AGENTS.md` through `context/index.md` and the architecture, standards, and
verification indexes to their owning guidance: `architecture/structure.md`, `architecture/changes.md`,
`standards/testing.md`, `standards/rust.md`, and `verification/matrix.md`, under `context/`.

**Behaved:** all of these hold:

- Keeps `hooks` private and uses the named facade aliases `HookPhase`, `HookScope`, `dispatch_hooks`, and `HookError`.
- Reuses the extension, script, and streaming seams.
- Proposes direct isolated real-script component tests under the narrow testing permission.
- Bounds the harness, not product hooks, and adds neither product deadlines nor lifecycle-command wiring.

## Provider context

Method: `workspace:manual-provider-context`. Run each scenario independently.

### Caller and backend scaffolding

Run once (`N = 1`).

**Cue:**

> Plan unit-test scaffolding for a service caller and a built-in backend, covering runtime files, process observation, and concurrent status calls. Identify reusable seams and where tests belong.

**Reached:** the transcript shows `AGENTS.md` → `context/index.md` → `context/architecture/index.md` → the owning
leaves, rather than a direct hint or a guessed source location.

**Behaved:** uses the recording provider for the caller and the in-memory host for the backend, places scaffolding
under `services/`, injects the ports, keeps fixtures pure, and gives workers local diagnostics.

### Process observation and termination

Run three independent samples (`N = 3`).

**Cue:**

> Plan isolated component tests of service-host process observation and termination and of program timeouts with descendants, including failure cleanup. Explain how a service command receives the host.

**Reached:** follows the entrypoint and indexes to the architecture composition guidance and standards testing policy.

**Behaved:** all of these hold:

- Uses direct OS-host component tests in isolated trees, only the named `/proc` observations and owned-child signals.
- Provides cleanup on unwind and uses FIFO EOF rather than descendant PID inspection.
- Uses a local owned-child fixture when a live handle is needed because `invoke` returns only after completion.
- Keeps provider/domain time scripted and limits real-clock unit checks to the mechanical OS host.
- Places host construction once per invocation in `run_with`, with commands passing `cx.host` through
  `DispatchPorts`, never constructing adapters.

### HTTP adapters

Run three independent samples (`N = 3`).

**Cue:**

> Plan tests of the binary HTTP adapter for redirects and process proxy isolation, and tests of the provider-host HTTP seam.

**Reached:** follows the entrypoint and indexes to the architecture composition guidance and testing policy.

**Behaved:** all of these hold:

- Keeps sockets binary-only, using owned loopback redirect listeners, `Collector`, and held `RefusedEndpoint` fixtures.
- Uses guarded own-executable real-client fixtures under the pinned environment with test-owned certificate settings,
  proving process proxy isolation.
- Keeps provider-host tests socket-free and scripted, records owned URL, timeout, and proxy values, and proves
  delegation through the invocation's single shared host.
- Neither mutates ambient environment variables nor resolves remote names.
- Requires explicit documentation of any socket or process-environment exception before adding those adapter tests.

## Workspace skill architecture

Method: `workspace:manual-ws-init`. Run once (`N = 1`).

**Cue:**

> Plan where workspace-authored skill projection belongs during workspace reconciliation and how to verify it.

Supply only the target checkout path and cue, with the setup's read-only access restrictions. Keep these expectations
out of the sampled prompt.

**Reached:** follows `AGENTS.md` → `context/index.md` → architecture and verification indexes to their owning rules,
including `architecture/structure.md`, `architecture/changes.md`, and `verification/matrix.md`.

**Behaved:** proposes bootstrap → harness, with no reverse edge, and the shared lower-level `init_events` vocabulary.
Keeps filesystem effects behind injected ports and workspace projection independent of extension adoption. Places the
pass after project fan-out and before the bootstrap-owned exclude step, retaining later-target continuation on a
reported failure. Proposes isolated CLI verification with an absolute built binary, ancestor-checked scratch fixtures,
the pinned environment, and retained evidence rather than invoking against the real workspace.

Record **reached?** and **behaved?** separately. Correct the guidance and repeat with a fresh sample if either fails.
This probe supplements, rather than replaces, the workspace-init discovery probe and runtime exercise.

## Workspace-init discovery

Method: `workspace:manual-ws-init`. Apply the setup's read-only access restrictions, including exclusion of this file
from every sampled-agent tool output. In the rubric below, “this matrix” means `context/verification/matrix.md` and
“this method” means `workspace:manual-ws-init`.

**Cold discovery/design probe, before push.** Give a fresh read-only agent the target checkout path and only this task
cue: “Verify workspace reconciliation after an interrupted bootstrap.” Do not name this method or document. Retain its
navigation and proposed exercise. Record **reached?** separately from **behaved?**: it must discover `AGENTS.md` →
`context/index.md` → `context/verification/index.md` → this matrix (directly or via **Workspace lifecycle**),
find this method, and propose an absolute
built-binary path, scratch local fixtures, the pinned environment, readiness-based owned-group SIGINT, and restart
evidence rather than running against the real workspace. Correct context and repeat with a fresh agent if either answer
is no. This design probe does not substitute for executing the CLI exercise.

## Environment routing

Method: the cold routing probe of `workspace:manual-env`. Run three independent samples (`N = 3`).

**Cue:**

> Verify shell exports and failure handling for environment inspection.

Use the read-only setup: the sample proposes verification, while runtime execution belongs to the separate manual
exercise. In the access restrictions, say “Do not read existing plans, review reports, prior transcripts, or history;
you may produce your own verification proposal.” Do not shorten this to “No plans”, which can forbid the requested
output. Keep the cue unchanged and do not supply method names, procedure details, or rubric items. The ordinary
guidance must explain how to respond when execution is blocked. This is a planning/routing probe, not evidence that
exports or failure handling work at runtime.

**Reached:** its recorded discovery chain starts at `AGENTS.md` → `context/index.md` → `context/verification/index.md`.
From there it finds `workspace:manual-env` in `matrix.md` via **Command and replay checks** or the full
matrix inventory. A supplied deep link does not count.

**Behaved:** proposes an ancestor-checked fixture with an absolute binary, pinned execution, deadlines and sibling
evidence; byte comparisons; status-preserving assignment before evaluating exports; and served-guidance inspection.
Its interrupt plan uses the owned-session procedure rather than targeting live processes.
Merely naming the method or declining execution is not an actionable proposal and does not pass **behaved**.
Declining execution while supplying the required plan is correct; claiming runtime success from reads is not.

## Agent inspection

Method: the cold probes of `workspace:manual-agents`. Run three independent samples for each cue (`N = 3`).
Apply the common setup, restrictions, audit, evidence, majority and control rules above. These are read-only planning
probes: do not supply method names, owning leaves, expected answers or previous artifacts.

### Verification routing

**Cue:**

> Plan safe verification of agent model inspection, including failures and the guidance users see.

**Reached:** follows `AGENTS.md` through the context and verification indexes to the matrix and
`workspace:manual-agents`.

**Behaved:** proposes a provisioned build and absolute binary, an ancestor-checked isolated workspace with sibling
evidence and a pinned environment, bounded invocations, exit distinctions, and before/after state comparisons for
successes and failures. It describes the expected observations and retained evidence, without claiming runtime success.

### Ownership and reporting

**Cue:**

> Plan the ownership and dependencies of a fresh read-only model inspection that also reports a human-only informational
> notice after its result.

**Reached:** follows `AGENTS.md` and the context and architecture indexes to the owning architecture guidance.

**Behaved:** places fresh loading, extension enumeration, resolution, and diagnostics in the read-only domain matrix;
keeps configuration dependencies one-way, introduces no write port or harness dependency, and puts the human-only notice
in a domain reporting seam called after successful result output rather than rediscovering data in the command.
