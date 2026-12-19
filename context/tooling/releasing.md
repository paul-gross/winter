# Releasing

How a maintainer prepares a release candidate, checks it before the tag, promotes it, and recovers from a failure. Back
to the [tooling index](./index.md). [development.md](./development.md) owns what each command and check does; the
policy comes from `wctx:release-*` in `winter-context:/release.md`. Writing a note is in
[changes/README.md](../../changes/README.md).

An agent stops before the tag. Pushing a tag is the maintainer's act, and nothing here is run to publish.

## Prepare a candidate

Start from a clean checkout of the branch to release, with the [release tools](./development.md#third-party-notices)
bootstrapped and `gh` logged in for reading only.

1. Check the notes, then cut them under the stable version, even for a candidate:

   ```bash
   cargo dev notes check
   cargo dev notes cut 0.2.0
   ```

2. Set `[workspace.package]` `version` in `Cargo.toml`, which the workspace's own packages inherit, to `0.2.0-rc.1`, then
   refresh the lockfile:

   ```bash
   cargo update --workspace --offline
   ```

3. Commit the notes, the changelog, the version and `Cargo.lock`. Run the full gate and the distribution check:

   ```bash
   cargo dev gate full
   cargo dev dist check
   ```

4. Push the branch and run the pre-tag check.

For a later candidate, run the cut again, raise the number to `rc.2`, and repeat.

## Check before the tag

The `dist` job of `check.yml` must have succeeded on a `push` of the exact commit, in the repository that will receive
the tag, a fork included. Its `cargo dev dist check` covers both required results: the generated workflow matches its
inputs, and the plan publishes prereleases with the expected assets.

Look up the push runs of the full commit SHA, then read the `dist` job of each:

```bash
gh run list --repo <owner/repo> --workflow check.yml --event push --commit <full-sha> --json databaseId
gh run view <run-id> --repo <owner/repo> --json jobs --jq '.jobs[]|select(.name=="dist")|.conclusion'
```

Every such run must report `success`. No run, or any other conclusion, means no tag. A `pull_request` run does not
count: it checks out a merge commit while reporting the branch head's SHA. Any later change to the commit starts the
check again.

## Tag

The maintainer tags the checked commit and pushes the tag. An agent stops here.

## Promote

Only the official repository promotes. Start from the highest official candidate of the version. Change only the
version, setting it to `0.2.0`, and refresh the lockfile with `cargo update --workspace --offline` as above; cut no notes, since the candidate's are reused. Then repeat the full gate and the
pre-tag check on the new commit. The [release tag check](./development.md#release-tag-check) requires the stable tree
to equal the candidate's apart from those two.

## Recover

The split is `announce`, the job that creates the release.

- **Before `announce`:** nothing is published. Fix the cause on the branch and prepare the next candidate.
- **During or after `announce`:** the release stays as published. Report the repository, tag, commit, job, target and
  failing asset or command. Never overwrite an asset and never move a tag.

A failed candidate needs a higher `rc.N`. A failed stable release needs a new version, which starts with a candidate.

## Prepare a fork

A fork rehearses a release without the official repository. On the fork only, and never merged back, set the package
repository URL to the fork and regenerate the workflow:

```bash
.tools/bin/dist generate
```

Run the same pre-tag check against the fork. A fork's run never counts for promotion. What the rehearsal must show is
`workspace:manual-release-rehearsal` in the [verification matrix](../verification/matrix.md).

## Evidence and limits

The launcher pin is owned by [development.md](./development.md#clean-install-check). Each target's install record is in
the tagged run's summary.

`paul-gross/winter` cannot publish, so official releases wait for the transfer. A release shows that the package
installs and runs; parity with the Python tool is reviewed separately.
