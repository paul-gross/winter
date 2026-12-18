https://github.com/user-attachments/assets/83f42f46-7aef-41f7-93d8-272435e69535

# Answering a question from two policy repositories

Guidance for coding agents tends to get pasted into the `AGENTS.md` of each repository, where the copies drift apart. In
Winter, it can live in a Git repository of its own, owned by the team responsible for it and added to any workspace that
needs it.

This workspace includes one repository from an observability team and one from compliance. Each has a short index saying
what it covers. Winter collects the indexes into `AGENTS.winter.md`, which the workspace's `AGENTS.md` imports.

We ask Claude which ID to log when debugging checkout and how long the logs can be kept. The question doesn't mention
either repository. Claude reads both indexes, opens the relevant files, and answers with `checkout_trace_id` and 36
hours, citing a rule from each.

There's no search service or plugin behind this. Claude has tools for finding and reading files, and the indexes are
short enough to load at the start of a session. They tell it which file to open when a question comes up, so the full
policies stay out of its context until it needs them.

When compliance changes the limit, they commit it to their repository and each workspace gets it on the next pull. Your
application repositories don't change.
