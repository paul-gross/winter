https://github.com/user-attachments/assets/27cb1b1c-1ed4-48a5-b7e9-bf04ff8b2b46

# Taking down a worker in one environment

What happens to orders while the payment worker is down? It's an awkward thing to test on a shared development stack,
because you have to take the worker away from everyone else.

In this workspace, Postgres, Redis, and Temporal run once in Docker and are shared. Checkout, payments, and the
storefront run separately for each environment under process-compose, with a port range assigned by Winter. We stop the
payment worker in `beta` from the dashboard, and five orders queue up in Temporal. When the worker comes back, its log
shows it working through them. `alpha` runs throughout.

At the end we tell Claude to "spin down beta services". It finds the command through `--help`, runs `service down` on
`beta`, then checks `service status` across the workspace and reports that `alpha` is still up. Services are addressed
by environment name, so Claude never has to search for process IDs or guess which of several identical workers belongs
to `beta`.

## What runs the processes

Winter doesn't supervise anything itself. Your services run under [Docker](https://www.docker.com),
[process-compose](https://github.com/F1bonacc1/process-compose), or [tmux](https://github.com/tmux/tmux), and you can
use more than one in the same workspace. `winter workspace service` is a small common interface over them: up, down,
restart, status, and logs. For anything beyond that, you or your agent can go straight to the underlying tool, whether
that means running `docker exec` in a container or attaching to a tmux session.

This also keeps services separate from the coding harness. A dev server started as a background task in an agent's
session is usually tied to that session, and can go away when the conversation ends. Services started through Winter
keep running until something stops them. One conversation can bring an environment up, a second can debug against it,
and a third can shut it down. You can close a conversation when its task is done, or start over with a clean context,
without having to rebuild the environment around it.
