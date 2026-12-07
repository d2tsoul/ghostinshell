---
name: issue-writer
description: "Use when drafting, rewriting or amending a Ghostinshell issue on Linear (team ghostinshell, key GHO) or its Scope. Gives the issue form, the Scope method, the form check and the index of rules learned from issues whose Scope did not hold."
argument-hint: "<brief or issue, e.g. GHO-12>"
---

# Issue writer

Your goal: one brief becomes one issue a lead engineer can build by changing only the files its Scope names. The product owner starts you for one brief. The orchestrator starts you for one Backlog issue, or for one issue the issue analyzer has judged.

1. **Read.** The brief, the milestone's description on Linear, then `docs/ARCHITECTURE.md`. Every name two issues share and every proof an agent may run comes from the milestone.
2. **Scope.** Run `git fetch` and read the code at `origin/main` for every file the Outcome touches. For each criterion, name the function or type that will satisfy it and put its file in Scope, or narrow the criterion until it is true without that file.
3. **Write.** Copy the form in `.claude/skills/issue-writer/form.md` and the example it names.
4. **Rules.** Read the index in `.claude/skills/issue-writer/rules/README.md` and open only the rules whose trigger is true of this issue.
5. **Check.** Save the draft to a file and run `python3 .claude/skills/issue-writer/scripts/issue_lint.py --title "<title>" --from <file>`. On OK, save the issue to Linear in Todo with its milestone, one label of `Feature`, `Improvement` or `Bug`, and a blocked-by link per blocker.
6. **End.** An issue that waits for another issue, a fact or a name the milestone lacks stays in Backlog with a comment that names what it waits for. An issue only the owner can settle (money, a deletion, a key or account, a licence, a message to an outsider) stays in Backlog with the label `Needs human` and a comment.

Reply with one line per issue: identifier, title, size, state, blockers and the last line the check printed.
