---
description: Explain that winter framework updates have ended and point to the Rust version
allowed-tools:
disable-model-invocation: true
---

# Workspace Update

This workspace no longer takes framework updates. Don't fetch, merge, or rebase anything from the `winter` remote. Tell
the user:

> This is the final version of Winter that uses the forking strategy, so there are no more updates to bring in. Winter
> is moving to a Rust CLI that you install. Its new home will be <https://github.com/c5xlabs/winter-workspace>.
>
> In the future, you will manage your own workspace repository, which isn't a fork of Winter. We recommend creating a
> new repository, or starting a fresh git history, rather than continuing your fork. Until you move, your workspace
> keeps working as it is.
