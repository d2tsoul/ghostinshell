"""Tests for issue_lint.py: python3 -m unittest test_issue_lint"""
import unittest

from issue_lint import lint

GOOD = """## Outcome

The status screen asks at 0, 250, 500 and 1000 ms, then every 1 s. Today `Model.follow()` sleeps a fixed 2 s.

## Scope

- `apps/ios/Kova/Swap/Status.swift`: `Model.follow()` paces from one fixed list.
- `apps/ios/KovaTests/StatusTests.swift`: criteria 1 and 2.

**Not in scope:** any server change.

## Acceptance criteria

- [ ] (1) Given six `sent` answers then `done`, when `follow()` runs, then the asks start at 0, 250, 500 and 1000 ms.
- [ ] (2) Given `done` first, then one request is made.

## Definition of Done

- [ ] Branch `gho-1-status-pace`.
- [ ] `make check` passes.

Size S. Blocked by: nothing. Shares `Status.swift` with `GHO-2`: the second one claimed waits.
"""
TITLE = "iPhone swap status asked at 0, 250, 500, 1000 ms, then every 1 s"


def kinds(title, text):
    return {line.split(":")[0] for line in lint(title, text)}


class IssueLint(unittest.TestCase):
    def test_the_short_form_passes(self):
        self.assertEqual(lint(TITLE, GOOD), [])

    def test_a_long_title_fails(self):
        self.assertEqual(kinds("x" * 91, GOOD), {"title"})

    def test_text_above_outcome_fails(self):
        self.assertEqual(kinds(TITLE, "The issue writer, for the lead engineer.\n\n" + GOOD), {"top"})

    def test_a_line_number_fails(self):
        self.assertEqual(kinds(TITLE, GOOD.replace("`Model.follow()` paces", "`follow()` (`Status.swift:135`) paces")), {"line numbers"})

    def test_a_commit_hash_fails(self):
        self.assertEqual(kinds(TITLE, GOOD.replace("Today ", "At 134a533a today ")), {"commit"})

    def test_an_extra_section_and_a_notes_block_fail(self):
        self.assertEqual(kinds(TITLE, GOOD.replace("## Scope", "## Why\n\nA story.\n\n## Scope")), {"sections"})
        self.assertEqual(kinds(TITLE, GOOD + "\n>>> Agent notes\n\nR1: checked.\n\n>>>\n"), {"agent notes"})

    def test_an_issue_link_and_struck_text_fail(self):
        linked = GOOD.replace("`GHO-2`", '<issue id="1" label="GHO-2" href="https://linear.app/x/issue/GHO-2/t" />')
        self.assertEqual(kinds(TITLE, linked), {"other issues"})
        self.assertEqual(kinds(TITLE, GOOD.replace("criteria 1 and 2.", "~~criterion 1~~ criteria 1 and 2.")), {"old text"})

    def test_too_long_for_its_size_fails(self):
        long_scope = GOOD.replace("**Not in scope:**", "\n".join(f"- `a/f{i}.ts`: `fn{i}` changes." + " x" * 80 for i in range(14)) + "\n\n**Not in scope:**")
        self.assertEqual(kinds(TITLE, long_scope), {"length"})


if __name__ == "__main__":
    unittest.main()
