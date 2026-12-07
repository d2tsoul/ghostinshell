#!/bin/bash
# Clean-room lock. Ghostinshell is MIT; the source of cmux is GPL-3.0-or-later.
# Refuses any Bash or WebFetch call that names that repository.
input=$(cat)
if printf '%s' "$input" | grep -qiE 'manaflow-ai/cmux'; then
  echo "Clean-room lock: the source of cmux is GPL and Ghostinshell is MIT, so its repository stays closed. Take the feature from https://cmux.com/docs or docs/ARCHITECTURE.md." >&2
  exit 2
fi
# The Zed editor's own crates (terminal, workspace, ui) are GPL-3.0-or-later.
# GPUI is Apache-2.0: its own repository and Zed's crates/gpui stay open.
if printf '%s' "$input" | grep -qiE 'zed-industries/zed([^a-z0-9_-]|$)' && ! printf '%s' "$input" | grep -qiE 'crates/gpui'; then
  echo "Clean-room lock: the Zed editor's crates are GPL and Ghostinshell is MIT, so its repository stays closed. GPUI is Apache-2.0: read https://github.com/zed-industries/gpui or https://gpui-kit.com/ instead." >&2
  exit 2
fi
exit 0
