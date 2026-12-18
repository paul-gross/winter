https://github.com/user-attachments/assets/20f52cce-48f8-4847-a29d-d3e7d36d4e9a

# Creating an environment with its own database

`git worktree add` gives an agent a copy of the code. To run the app it still needs dependencies, a database, and some
data, and those steps usually live in a setup script or a wiki page. In Winter you declare them in the workspace
configuration, and `provision` runs them for each environment.

In the video, `env create` adds a worktree for each of 11 repositories. `provision` then creates a Postgres database and
a Temporal namespace, and loads three sample orders. We do this by hand for `feature-returns`.

Then we ask Claude to set up `feature-refunds` and check that its orders match. It runs the same three commands we did:
`env create`, `provision`, and `service up`. Everything specific to this shop, such as how to create the Temporal
namespace, is already in the workspace configuration, so Claude doesn't have to work it out or improvise. It finishes by
querying both databases and comparing the rows.

Both environments use the same Postgres server with a database each. That takes less memory than a container per
environment, and an agent can still run a destructive migration without affecting anyone else. How far to isolate is up
to you, since the steps are your own shell commands. They run in three stages (dependencies, resources, data), and you
can rerun one stage when you only need to reload the data.
