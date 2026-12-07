# Rules of the issue writer

Each rule is a lesson from one issue whose Scope did not hold. The issue analyzer is the only writer of this folder. A rule's file and its index line change together.

At most 10 rules. An eleventh merges into the nearest rule, or replaces the rule with the fewest cases whose last case is oldest. A check a script can make belongs in `../scripts/issue_lint.py`.

## Index

Each line is a trigger. When it is true of the issue you are writing, open the file and check the draft against its test.

<!-- rules start -->
<!-- rules end -->

## A rule file, `R<n>.md`

```
### R<n>. <the rule, one sentence>
- The test: <how to check a draft against it>
- Level: candidate | recurring | strong
- Cases: `GHO-123` (cases/GHO-123.md), ...
```

Level counts cases: 1 is candidate, 2 is recurring, 3 or more is strong. The index line is the trigger only: what an issue must do for the rule to apply, in one line.

## A case file, `cases/GHO-<number>.md`

```
# GHO-<number>: <title>
Verdict: HOLDS | GAP
- <file>: criterion <n>. REAL GAP | BEYOND OUTCOME | NOT NEEDED. <one sentence, with file and symbol>
Cause: <the writing step that missed it>
Fix: <Scope lines, or the criterion change plus a follow-up>
Rule: R<n> added | R<n> raised to <level> | none
```
