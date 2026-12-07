# The batch check

Your goal: the new issues of one batch agree with each other. Read every one with `get_issue`, side by side.

1. **Names.** A shared name is spelled the same in every issue, and is the milestone's.
2. **Shared files.** Every file two issues change has a merge order, on both issues.
3. **Proofs.** Every `After the merge` line is a command an agent may run, and it shows the outcome, beyond the app having started.
4. **Links.** Every blocker an issue names is a blocked-by link on Linear.
5. **Owner stops.** Every closing line for the owner is a real stop: money, a deletion, a key or account, a licence, a message to an outsider.
6. **Fix.** For an issue that fails, write what is wrong in one comment on it and start a new issue writer for it. Its changed lines carry `(PO amendment, <date>)`. The writer changes the issue; you change none.

Reply with one line per issue: OK, or what failed and that a writer was started.
