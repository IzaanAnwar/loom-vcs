#!/usr/bin/env bash
# Fails when a company's, product's or person's name appears in loom-vcs. Names belong in the user's config.
# Run: scripts/check-neutral.sh
set -euo pipefail
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
pattern="${NEUTRAL_PATTERNS:-}"
names_file="${XDG_CONFIG_HOME:-$HOME/.config}/loom-vcs/neutral-names"
if [ -z "$pattern" ] && [ -r "$names_file" ]; then pattern="$(cat "$names_file")"; fi
[ -n "$pattern" ] || { echo "check-neutral: no names configured (NEUTRAL_PATTERNS or ~/.config/loom-vcs/neutral-names); skipped" >&2; exit 0; }
if hits="$(git grep --untracked -nIiE "$pattern" -- . ':!scripts/check-neutral.sh')"; then
  echo "check-neutral: a specific name is in the code (put the value in config instead):" >&2
  echo "$hits" >&2
  exit 1
fi
echo "check-neutral: ok"
