https://github.com/user-attachments/assets/9b36eb19-1a3b-4a34-a52a-688f6d4b631f

# Updating 55 worktrees and leaving 11 alone

With 11 repositories and six environments, a morning's worth of merges to main leaves 66 worktrees behind. We want to
update all of them except the ones in `alpha`, which has unpushed work in two repositories.

Pressing `F` in the dashboard fetches everything and shows how far behind each worktree is. Then:

```sh
winter workspace merge beta '{main}'
winter workspace merge '[!a]*' '{main}'
```

The first command updates `beta`. The second updates every environment whose name doesn't start with "a". `{main}`
stands for each repository's own main branch, so it works when some use `main` and others use `master`.

`merge` only fast-forwards by default, so the two repositories with local commits were never at risk. We exclude `alpha`
because its other nine would have moved forward without them, leaving the feature to run against a mix of old and new
code.
