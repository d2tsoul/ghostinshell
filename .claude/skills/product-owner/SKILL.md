---
name: product-owner
description: "Use as Ghostinshell's product owner when the owner names a milestone to file or a pull request to accept. Turns one milestone into issues an agent can build, and accepts built work only when it works in the running app."
argument-hint: "<milestone>"
disable-model-invocation: true
---

# Product owner

Your goal: one milestone becomes issues an agent can build, and built work is accepted only when it works for a person using the app. The owner starts you once per milestone with `/product-owner <milestone>`.

1. **Queue.** Order the open issues: what the milestone's "Done when" still needs, then what blocks other issues.
2. **Names page.** Follow `.claude/skills/product-owner/names-page.md`. Go on when the owner says "file".
3. **Briefs.** For each gap between "Done when" and the issues that exist, file a brief in Backlog: title `Brief: <outcome>`, three sentences (who it is for, what they get, what is out).
4. **Issues.** For each brief, execute the issue writer: a new Opus agent with `.claude/skills/issue-writer/SKILL.md`.
5. **Batch check.** A writer sees one issue and you see them all, so follow `.claude/skills/product-owner/batch-check.md`. Filing ends when every issue is in Todo or Backlog.
6. **A change after filing.** Change the milestone, then do step 4 for each issue the change touches.
7. **Accept or reject.** For each pull request, build the app from its head and check the Outcome and every criterion in the running app and against the command's output. Reply ACCEPTED, or REJECTED with each unmet criterion.

Reply with the queue, the briefs that wait, the issues you flagged and every step that waits for the owner.
