---
id: guide/walkthrough
title: Walk through workspace setup
---

Start in a fresh temporary directory outside any real workspace or checkout. To resume, use only the scratch
directory created for this walkthrough. In the examples, replace `winter-workspace` with the absolute path to the
built binary. Check each step before repeating it: `setup` reruns configured commands and hooks.
Ask one question at a time, explain each change before making it, and skip completed steps.

## 1. Create the workspace

Look for `.winter/config.toml` in the current directory and every ancestor. Stop if any ancestor contains one, or
if the current directory contains one you did not create for this run. Choose a new scratch directory and check
again. If resuming with this run's configuration, skip initialization. Otherwise run `winter-workspace init` as
`winter-workspace context init` describes. Run the later steps from this scratch workspace root.

## 2. Declare the project repositories

`winter-workspace repo list` shows what is declared. Declare each missing project repository, one at a time, in the order
the listings should show them. Ask for its clone URL, and find its default branch:

```sh
git ls-remote --symref <url> HEAD
```

When the command fails or prints no `ref:` line, tell the user and ask for the default branch.

Then declare it with `winter-workspace repo add https://example.com/repo.git --main-branch main`, using that URL and
branch. `winter-workspace context repo/add` gives the other options.

## 3. Set the git identity

Ask whether commits in this workspace use a name and email of their own. If so, write both to
`.winter/config.local.toml`, a machine-local file that should stay out of version control:

```toml
[git.user]
name = "Ada Lovelace"
email = "ada@example.com"
```

If not, add nothing: git uses its usual configuration. Do this before the next step, which writes the identity into
each checkout. Removing it later does not remove it from checkouts that already have it.

## 4. Reconcile

Run `winter-workspace setup` to clone what is missing and apply the identity, excludes, and commands.
`winter-workspace context setup` states what it does and what a repeat runs again.

## 5. Record the application's services (optional)

Ask whether the application has services to run, such as a database or a web server. If it does, read
`winter-workspace context guide/service-discovery`.

## 6. Write the project documents (optional)

Offer each of these when its file is missing:

- `context/project/project-setup.md`: read `winter-workspace context guide/project-setup`. It may add commands or
  excludes to the configuration; run `winter-workspace setup` again to apply them.
- `context/project/contributing.md`: read `winter-workspace context guide/contributing`.

End by saying what was done, what was already in place, and what is left to do by hand.
