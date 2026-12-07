# The issue form

An issue reads like one a person would hand a colleague: fix this, here is the function, here is what to change. `scripts/issue_lint.py` checks every limit below; change both together.

```
<title: what changes, at most 90 characters>

## Outcome
<What is true after the pull request. Then what is wrong today and in which function. At most 450 characters.>

## Scope
- `crates/gis-core/src/file.rs`: `function_or_type` and what changes in it, one line of at most 220 characters.

**Not in scope:** <one line>

## Acceptance criteria
- [ ] (1) Given ... when ... then ...   <at most 7, each at most 350 characters, each one case a command can run: this input, this result>

## Definition of Done
- [ ] Branch `gho-123-short-name`, pull request titled as this issue.
- [ ] `make check` passes.
- [ ] After the merge: <a command the milestone says an agent may run> shows <the outcome>.

Size M. Blocked by: nothing.
```

A whole issue to copy is `examples/one-function.md`, with the title `A size in the config such as 10MB parses to bytes`.

- The description starts at `## Outcome`. Linear records who wrote it and when.
- Those four headings and no others. Why belongs in the Outcome's second sentence. A design longer than that is an investigator's finding, posted as a comment, that the Outcome names.
- Name the function or type. Line numbers, line counts and commit hashes go stale when `main` moves, so the check refuses them.
- Scope says which file and what changes in it. How to write it is the lead engineer's plan: leave out signatures, call-site lists and nested bullets.
- A change that makes a table in `docs/ARCHITECTURE.md` untrue names that file and `docs/architecture.html` in Scope.
- Another issue is written `GHO-123` in backticks, at most three of them.
- Closing lines, after the Definition of Done, 600 characters together: `Size`, `Blocked by:`, `Shares <file> with ...`, and where they apply `Approval:` (a budget or a limit) and `For the owner:` (a step that waits for the owner).
- Total length: XS 1,500, S 2,500, M 4,000, L 6,000 characters. Over that it is two issues.
- A later change to a Scope line or a criterion carries a tag: `(PO amendment, <date>)` or `(analyzer amendment, <date>)`. The issue keeps the new wording; the old wording and the reason go in one comment.
- A rewrite sends only the part that changed (`save_issue` with `patch`).
