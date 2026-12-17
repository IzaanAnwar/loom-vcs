#!/usr/bin/env bash
# Fails on code that switches a test or a guard off: `if false`, `|| true`, `#[ignore]`, commented-out asserts, `todo!`.
# Run: scripts/check-no-skips.sh (vendor/jj-local-working-copy/ is upstream code kept as published and is skipped)
set -euo pipefail
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
pattern='if false|\|\| true|#\[ignore|^\s*//\s*(debug_)?assert|todo!\(|unimplemented!\('
if hits="$(git grep --untracked -nIE "$pattern" -- '*.rs' '*.sh' '*.yml' ':!scripts/check-no-skips.sh' ':!vendor/jj-local-working-copy/')"; then
  echo "check-no-skips: a test or guard is switched off:" >&2
  echo "$hits" >&2
  exit 1
fi
echo "check-no-skips: ok"
