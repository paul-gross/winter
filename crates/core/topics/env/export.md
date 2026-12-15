---
id: env/export
title: Scope environment variables
---

`winter-workspace env export SCOPE` prints one scope's variables as POSIX-shell `export KEY=value` lines; add `--resolve` to
run value lookups.
Values are shell-quoted, including empty values, quotes, and newlines. No heading or other result accompanies them.
Check the command's exit status before evaluating its output:

```sh
if scope_env="$(winter-workspace env export alpha)"; then
    eval "$scope_env"
fi
```

Use the absolute path to `winter-workspace` if the binary is not on `PATH`. The same exit-status check applies with
`--resolve`. An `eval` alone does not preserve the command substitution's failure status. A configuration, scope, resolution, or
lookup failure exits 1, prints a diagnostic on stderr, and prints nothing on stdout. An interrupted lookup ends with
the aborted notice and exit 1.

## Identity and configuration

`workspace` is the workspace scope, with index 0. A feature scope needs an entry in `[env_index]` in
`.winter/state.toml`. Both `env create` and `setup --all` can record one; neither an alias nor a directory alone
registers it. An unknown name or a recorded index in the reserved, buffer, or out-of-layout
slots is refused. Inspection allocates no index and writes no workspace file.

The base variables are `WINTER_ENV`, `WINTER_ENV_INDEX`, `WINTER_PORT_BASE`, `WINTER_WORKSPACE_PORT_BASE`, and
`WINTER_SERVICE_PREFIX`. A feature's port base is `base_port + index * ports_per_env`. The workspace scope omits
`WINTER_PORT_BASE`: it prints no `unset`, so evaluating its output does not clear a stale value in your shell.

Configuration is loaded from `.winter/config.toml` and then `.winter/config.local.toml`. Local environment bands
replace shared bands of the same name, not individual keys recursively: local `[env.feature.vars]` replaces all shared
feature variables, leaving workspace and named bands intact.

The workspace scope uses `[env.workspace.vars]`. A feature uses that band, then `[env.feature.vars]`, then
`[env.<name>.vars]`; later bands win for the same key. Workspace-band entries cannot read feature or named-band
values, or `WINTER_PORT_BASE`. Templates use `${NAME}` and integer offsets such as `${WINTER_PORT_BASE+1}`.

## Masked inspection and real values

Without `--resolve`, no command entry runs. Its non-private key prints `'<unresolved:command>'`, and references to that
key use the placeholder too. Names that a dotenv or JSON lookup would import are unknown until resolution; references
to those names can therefore fail during masked inspection.

**`--resolve` runs configured commands and prints real values, including secrets.** It emits no extra warning at
runtime. Avoid sending that output to logs or shared captures. Winter does not persist the resolved values to workspace
files, but a lookup program can have its own side effects. A failing lookup's stderr is included in its diagnostic and
can itself expose values.

Command entries default to `shell = false`: words are split before template substitution, so a substituted value cannot
add arguments. With `shell = true`, the command runs through `/bin/sh -c`. Winter refuses `${NAME}` substitution of a
command-derived value into shell text, but does not prevent the shell's own `$NAME` expansion from its environment;
use quoted shell expansion, such as `"$NAME"`, when that is intended.

Lookups run from the workspace root, with null stdin and a fixed 30-second deadline. With a controlling terminal they
remain in Winter's process group and can open the terminal to prompt, for example for a passphrase or MFA. A timeout
or interrupt kills only the lookup's direct process; descendants may survive. Without a controlling terminal, as under
an agent or CI, each lookup leads its own process group, which a timeout or interrupt kills whole.
