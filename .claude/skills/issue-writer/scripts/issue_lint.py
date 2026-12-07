#!/usr/bin/env python3
"""Form and length check for a Ghostinshell issue draft (an issue is
"fix this, here is the function, here is what to fix", not a story).

  python3 issue_lint.py --title "<title>" --from <draft file>

Prints one FAIL line per broken limit and exits 1, or prints OK and exits 0.
The limits are the ones ../form.md states; change both together.
"""
import argparse
import re
import sys

TITLE_MAX = 90
OUTCOME_MAX = 450
SCOPE_BULLET_MAX = 220
CRITERIA_MAX = 7
CRITERION_MAX = 350
DOD_MAX = 500
CLOSING_MAX = 600
TOTAL_MAX = {"XS": 1500, "S": 2500, "M": 4000, "L": 6000}
CLOSING = re.compile(r"(?m)^(Size |Blocked by:|Shares |Approval:|For the owner:)")
OTHER_ISSUES_MAX = 3
SECTIONS = ["outcome", "scope", "acceptance criteria", "definition of done"]

LINE_REF = re.compile(r"(?:\.[A-Za-z]{1,6}|`):\d+|\(\d+ lines?\b|\blines? \d+")
COMMIT = re.compile(r"\b(?=[0-9a-f]*\d)(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}\b")
ISSUE = re.compile(r"\bGHO-\d+\b")
BULLET = re.compile(r"^[*-] ")


def split_sections(text):
    """Returns (text above the first heading, [(heading, body), ...])."""
    parts = re.split(r"(?m)^##+ +(.+?)\s*$", text)
    pairs = [(parts[i].strip().lower(), parts[i + 1]) for i in range(1, len(parts), 2)]
    return parts[0], pairs


def lint(title, text):
    fails = []
    if len(title) > TITLE_MAX:
        fails.append(f"title: {len(title)} characters, at most {TITLE_MAX}")
    above, pairs = split_sections(text)
    if above.strip():
        fails.append("top: nothing goes above ## Outcome (no author, date, commit, queue order or quote)")
    names = [name for name, _ in pairs]
    if names != SECTIONS:
        fails.append(f"sections: found {names}, want exactly {SECTIONS}")
    body = dict(pairs)
    if re.search(r"(?m)^(\+\+\+|>>>)", text):
        fails.append("agent notes: no collapsed notes block; rule checks are not written into the issue")

    outcome = body.get("outcome", "").strip()
    if len(outcome) > OUTCOME_MAX:
        fails.append(f"outcome: {len(outcome)} characters, at most {OUTCOME_MAX}")

    scope = body.get("scope", "")
    for line in scope.splitlines():
        if re.match(r"^\s+[*-] ", line):
            fails.append(f"scope: no nested bullets ({line.strip()[:60]}...)")
        elif BULLET.match(line):
            if not re.match(r"^[*-] `[^`]+`", line):
                fails.append(f"scope: a bullet starts with the file path in backticks ({line[:60]}...)")
            if len(line) > SCOPE_BULLET_MAX:
                fails.append(f"scope: bullet of {len(line)} characters, at most {SCOPE_BULLET_MAX} ({line[:60]}...)")

    criteria = [l for l in body.get("acceptance criteria", "").splitlines() if BULLET.match(l)]
    if len(criteria) > CRITERIA_MAX:
        fails.append(f"criteria: {len(criteria)}, at most {CRITERIA_MAX} (more means two issues)")
    for line in criteria:
        if len(line) > CRITERION_MAX:
            fails.append(f"criteria: one of {len(line)} characters, at most {CRITERION_MAX} ({line[:60]}...)")

    dod = body.get("definition of done", "")
    first = CLOSING.search(dod)
    dod_own = dod[: first.start()].strip() if first else dod.strip()
    closing = dod[first.start():].strip() if first else ""
    if len(dod_own) > DOD_MAX:
        fails.append(f"definition of done: {len(dod_own)} characters, at most {DOD_MAX}")
    if len(closing) > CLOSING_MAX:
        fails.append(f"closing lines: {len(closing)} characters, at most {CLOSING_MAX}")
    if "~~" in text:
        fails.append("old text: no struck-through text; the old wording goes in the amendment comment")

    refs = LINE_REF.findall(text)
    if refs:
        fails.append(f"line numbers: {len(refs)} found; name the function or type, never a line or a line count")
    if COMMIT.search(text):
        fails.append("commit: no commit hash in an issue")
    others = set(ISSUE.findall(text))
    if len(others) > OTHER_ISSUES_MAX:
        fails.append(f"other issues: {len(others)} named, at most {OTHER_ISSUES_MAX}")
    if re.search(r"<issue |linear\.app/", text):
        fails.append("other issues: write `GHO-123` in backticks, never a link")

    size = re.search(r"(?m)^Size (XS|S|M|L)\b", text)
    if not size:
        fails.append("size: a closing line starts 'Size XS', 'Size S', 'Size M' or 'Size L'")
    else:
        cap = TOTAL_MAX[size.group(1)]
        if len(text) > cap:
            fails.append(f"length: {len(text)} characters, at most {cap} for size {size.group(1)}")
    return fails


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--title", required=True)
    parser.add_argument("--from", dest="path", required=True)
    args = parser.parse_args()
    with open(args.path, encoding="utf-8") as handle:
        fails = lint(args.title, handle.read())
    for line in fails:
        print("FAIL " + line)
    if not fails:
        print("OK")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
