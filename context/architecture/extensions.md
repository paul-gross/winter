# Extension consumers

An extension consumer is a step that takes something from the repositories the workspace declares as extensions: a
projection, a context row, an exclude line, a hook, a probe, a dependency. Every consumer reads membership, adoption,
and manifests the same way, so that one command acts on one consistent view of the extensions.

## Membership

Membership is the `ExtensionSet` that `extensions::resolve` answers for the loaded workspace. A step never builds it
from the configuration's repository entries itself. A command resolves once and hands that set to every step that needs
it. Two flows resolve more than once:

- `setup`, in `bootstrap::reconcile`, resolves once after the projects target to decide the standalone target, and again
  after the standalone fan-out to decide eligibility and exclude blocks. Every later extension step of `setup` takes
  that second set.
- Hook dispatch resolves at each dispatch, so a command that dispatches for several targets resolves once per dispatch.

After a checkout it made itself, a step calls `extensions::refresh_manifest` on that member to see the manifest the
checkout brought, rather than resolving again.

## Adoption

Whether a step takes a contribution from an extension is the answer of `extensions::adopts` for the workspace's
`adopt_extensions` mode, that `Extension`, and the `Contribution` the step consumes — and nothing else. A step does not
consult `RepositoryCommon::extension`, the mode on its own, or whether `winter-ext.toml` exists; `adopts` already weighs
all of them. A new kind of contribution is a new `Contribution` that `adopts` answers, not a test inside the step.

The one departure is `agent_models::overrides::check_overrides`, which asks `adopts` under `all` when the workspace's
mode is `none`, because it reads agents even when nothing is projected.

## Manifests

`extensions::load_manifest` is the one reader of `winter-ext.toml` for contributions; pass the member's `manifest` flag
as `present`. It caches nothing, so a step calls it on each use and keeps no manifest between uses. A step that acts on
what a manifest declares, by writing a file or starting a program, does so in its own code after the load returns;
`load` itself never writes or starts anything. The lint exemption pass is separate: it reads the manifest of the
checkout under check, without membership or adoption.

Legacy service declarations in a manifest are never executed as providers; the lifecycle-hook policy for them is owned
by the `env/destroy` topic of `winter-workspace context`.

A failed load is a `ManifestError`. A step reporting it as a repository error uses `RepoMessage::Manifest` holding the
error; hook dispatch carries it inside its own `RepoMessage` variant instead. Code that distinguishes manifest failures
matches the variant, never the rendered text — a malformed `[excludes]` table, for instance, is
`ManifestError::ExcludesDeclaration`. What a step does with a failed load (report it, fail the run, skip the extension,
or carry on without it) is that step's contract, not the loader's.

## Warnings

A warning about one extension, reported as an event, is an `InitEvent::RepoAction` with `Action::ExtensionWarning`, the
extension's name as `repo`, its source as `location`, and the warning as `detail`. A step whose contract writes a
WARNING log record writes it through the `Diagnostics` it was handed, never as its own line on stdout or stderr.

A step on a fan-out worker has no `Diagnostics`. Its warning is an event with an action of its own, such as
`Action::AgentParseWarning`, and `harness::init_steps::deliver`, run on the calling thread for each event, writes the
log record before the sink receives the event. A new kind of such action is added to `deliver`.
