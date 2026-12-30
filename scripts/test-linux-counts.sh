#!/usr/bin/env bash
# Run with bash scripts/test-linux-counts.sh. No browser or Cargo build needed.
set -euo pipefail

# shellcheck source=scripts/linux-test-counts.sh
source "$(dirname "${BASH_SOURCE[0]}")/linux-test-counts.sh"

expect_rejection() {
  local label=$1
  shift
  if "$@" >/dev/null 2>&1; then
    echo "FAIL: accepted $label" >&2
    exit 1
  fi
}

# Use the actual Node reporters, including a non-test line like npm emits.
work=$(mktemp -d "${TMPDIR:-/tmp}/hr-linux-counts.XXXXXX")
trap 'rm -rf "$work"' EXIT
echo 'require("node:test")("one", () => {});' >"$work/one.test.cjs"
for reporter in tap spec; do
  log="$work/$reporter.log"
  echo "> node --test" >"$log"
  node --test --test-reporter="$reporter" "$work/one.test.cjs" >>"$log"
  check_node_result "$reporter" 1 1 "$log"
  expect_rejection "wrong $reporter total" check_node_result "$reporter" 2 2 "$log"
  expect_rejection "duplicate $reporter summary" check_node_result "$reporter" 1 1 <(cat "$log" "$log")
  expect_rejection "truncated $reporter summary" check_node_result "$reporter" 1 1 <(sed '/ todo /d' "$log")
  for field in fail cancelled skipped todo; do
    expect_rejection "$reporter $field" check_node_result "$reporter" 1 1 <(sed "s/ $field 0$/ $field 1/" "$log")
  done
done
expect_rejection "mixed reporters" check_node_result mixed 1 1 <(sed 's/^# pass /ℹ pass /' "$work/tap.log")
expect_rejection "invalid count" check_node_result invalid 1 1 <(sed 's/ todo 0$/ todo ?/' "$work/tap.log")
expect_rejection "missing summary" check_node_result empty 1 1 /dev/null
expect_rejection "empty suite" check_node_result zero 0 0 <(sed -E 's/ (tests|pass) 1$/ \1 0/' "$work/tap.log")
echo "Node result checks passed."
