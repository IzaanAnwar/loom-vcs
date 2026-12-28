#!/usr/bin/env bash
# Fails on references to plans, reviews or tickets in comments, which no reader of this repository has: a label in
# parentheses such as `(A1)`, `(A1, B2)` or `(4.5)`, or a ticket key. State the rule itself instead.
# Run: scripts/check-no-ids.sh
set -euo pipefail
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
label='\(([A-Z][0-9]+|[0-9]+\.[0-9]+)([ ,][^)]*)?\)'
# A ticket key is capitals, a dash and two or more digits; names of standards and checksums are not tickets.
ticket='(^|[^A-Za-z0-9])[A-Z]{2,6}-[0-9]{2,}'
standard='(CRC|SHA|ISO|RFC|UTF|CVE)-[0-9]'
pattern="(//|#).*($label|$ticket)"
files=(-- '*.rs' '*.sh' '*.yml' '*.toml' ':!scripts/check-no-ids.sh')
if hits="$(git grep --untracked -nIE "$pattern" "${files[@]}" | grep -vE "$standard")"; then
  echo "check-no-ids: a plan, review or ticket reference is in a comment (state the rule instead):" >&2
  echo "$hits" >&2
  exit 1
fi
echo "check-no-ids: ok"
