---
name: issue-analyzer
description: "Use for /issue-analyzer GHO-123, 'was this issue written right', or when a Ghostinshell issue failed review twice or its work needed a file outside its Scope. Judges the issue on its text and the code, finds the writing practice behind any gap and adds the lesson to the issue writer's rules."
argument-hint: "<issue, e.g. GHO-12>"
---

# Issue analyzer

Your goal: say whether one issue's Scope held, find the writing practice behind any gap, and record the lesson where the next issue writer reads it. The orchestrator starts you for an issue that failed review twice or whose work needed a file outside its Scope. The owner starts you with `/issue-analyzer GHO-<number>`.

1. **Blind read.** Read the issue's description and the code it was written against (`git rev-list -1 --before=<createdAt> origin/main`). Its comments and its pull request stay closed until step 3, so that the verdict is your own.
2. **Verdict.** For each criterion, name the function and the file that would satisfy it. Write HOLDS, or GAP with each file the work needs outside Scope and the file and symbol that show it.
3. **Finding.** Now read the comments and the reviewer's findings, and sort each out-of-Scope file they name: REAL GAP (a criterion as first written needs it), BEYOND OUTCOME (a follow-up issue is right) or NOT NEEDED (the fix fits inside Scope).
4. **Cause.** For each REAL GAP, name the writing step that missed it: code that moved after the issue was written, a caller nobody traced, a criterion wider than Scope, a test with nowhere to live, or a new cause in a few words.
5. **Fix.** Post one comment on the issue: the Scope lines to add or the criterion to narrow, tagged `(analyzer amendment, <date>)`. The issue writer makes the change.
6. **Rule.** Record the case and its rule as `.claude/skills/issue-writer/rules/README.md` says, in the main checkout, and name the files you wrote so the owner commits them.

Reply with the verdict, the cause of each gap, the fix, the rule you added or raised, and the files you wrote.
