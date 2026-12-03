#!/usr/bin/env bash
# Capture the MCP client-timeout fixtures for the installed Claude Code and
# Codex CLIs, check them against what the panel service assumes, and print the
# GENERATION_REUSE entry for each version that qualifies.
#
#   scripts/verify-backend-reuse.sh [--no-write] [claude] [codex]
#
# Each backend runs once through cli/src/agent_panel/fixtures/capture/drive.mjs
# with MCP_TIMEOUT_S=5 against the stub MCP server (no browser, no build). The
# CLI must be on PATH and logged in; each run is one short model turn plus a
# second one-word turn. Passing captures are redacted and written to
# cli/src/agent_panel/fixtures/<backend>-<version>-mcp-timeout{,.stdin,.mcp}.jsonl
# (unless --no-write). Then add the printed entry to GENERATION_REUSE in
# cli/src/agent_panel/service.rs and run cargo test there: the service tests
# check every listed version against its fixture. See fixtures/README.md.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
fixtures="$repo/cli/src/agent_panel/fixtures"
capture="$fixtures/capture"
write=1
backends=()
for arg in "$@"; do
  case "$arg" in
    --no-write) write=0 ;;
    claude|codex) backends+=("$arg") ;;
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    *) echo "unknown argument: $arg (expected claude, codex or --no-write)" >&2; exit 2 ;;
  esac
done
[ ${#backends[@]} -gt 0 ] || backends=(claude codex)
command -v node >/dev/null || { echo "node is required" >&2; exit 2; }

work=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/backend-reuse.XXXXXX")" && pwd -P)
trap 'rm -rf "$work"' EXIT
email='[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}'
entries=()
failed=0

for backend in "${backends[@]}"; do
  if ! command -v "$backend" >/dev/null; then
    echo "== $backend: not installed, skipped"
    continue
  fi
  echo "== $backend: $("$backend" --version 2>/dev/null | head -1)"
  (cd "$work" && MCP_TIMEOUT_S=5 node "$capture/drive.mjs" "$backend" . mcptimeout >/dev/null 2>"$work/$backend.drive.log") || true
  raw="$work/$backend-mcptimeout"
  for kind in stdout stdin mcp; do
    REDACT_WORK="$work" REDACT_CAPTURE="$fixtures" \
      node "$capture/redact.mjs" "$raw.$kind.jsonl" "$work/$backend.$kind.redacted.jsonl"
  done
  if ! node "$capture/check-timeout.mjs" "$backend" "$work/$backend.stdout.redacted.jsonl" \
      "$work/$backend.mcp.redacted.jsonl" >"$work/$backend.verdict.json"; then
    cat "$work/$backend.verdict.json"
    tail -5 "$work/$backend.drive.log" >&2 || true
    echo "$backend: the capture does not show what generation reuse assumes; do not list this version" >&2
    failed=1
    continue
  fi
  version=$(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")).version)' "$work/$backend.verdict.json")
  node -e 'const v=JSON.parse(require("fs").readFileSync(process.argv[1],"utf8"));console.log(`   checks passed; client cancelled the call: ${v.cancelled}; turn ended ${v.timing.turnEndedAfterMs} ms and stub replied ${v.timing.replyAfterMs} ms after the call`)' "$work/$backend.verdict.json"
  # Nothing of this machine may reach a committed fixture.
  leaks=$(grep -n -o -E -e "$email" -e "$HOME" -e "/Users/$(id -un)([^A-Za-z0-9]|$)" -e "backend-reuse\.[A-Za-z0-9]+" \
    "$work/$backend".*.redacted.jsonl | grep -v 'example\.invalid' || true)
  if [ -n "$leaks" ]; then
    echo "$leaks" | head -10 >&2
    echo "$backend: redaction left personal data in the capture; extend capture/redact.mjs" >&2
    failed=1
    continue
  fi
  name="$backend-$version-mcp-timeout"
  if [ "$write" = 1 ]; then
    cp "$work/$backend.stdout.redacted.jsonl" "$fixtures/$name.jsonl"
    cp "$work/$backend.stdin.redacted.jsonl" "$fixtures/$name.stdin.jsonl"
    cp "$work/$backend.mcp.redacted.jsonl" "$fixtures/$name.mcp.jsonl"
    echo "   wrote cli/src/agent_panel/fixtures/$name{,.stdin,.mcp}.jsonl"
  fi
  entries+=("(\"$backend\", \"$version\")")
done

if [ ${#entries[@]} -gt 0 ]; then
  echo
  echo "Add to GENERATION_REUSE in cli/src/agent_panel/service.rs (if not listed yet):"
  for entry in "${entries[@]}"; do echo "    $entry,"; done
fi
exit "$failed"
