#!/usr/bin/env bash
# End-to-end proof that Vela's usage ledger equals what OpenCode reports for the
# turns Vela drove. Starts a real `opencode serve` against a local stub provider
# and an isolated engine. No credentials, no network egress, no user profile.
#
#   bash scripts/usage-proof.sh
#
# Everything is written under /tmp/vela-usage-proof. Override with
# VELA_USAGE_PROOF_DIR. Requires `opencode` v2 on PATH or VELA_OPENCODE_BINARY.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROOF_DIR="${VELA_USAGE_PROOF_DIR:-/tmp/vela-usage-proof}"

if [[ "$PROOF_DIR" != /tmp/vela-usage-proof* ]]; then
  echo "refusing to use VELA_USAGE_PROOF_DIR=$PROOF_DIR (must be under /tmp/vela-usage-proof)" >&2
  exit 2
fi

OPENCODE_BIN="${VELA_OPENCODE_BINARY:-$(command -v opencode || true)}"
if [[ -z "$OPENCODE_BIN" ]]; then
  echo "opencode not found on PATH; set VELA_OPENCODE_BINARY" >&2
  exit 2
fi

mkdir -p "$PROOF_DIR/runs" "$PROOF_DIR/artifacts" "$PROOF_DIR/tmp" \
  "$PROOF_DIR/xdg-data" "$PROOF_DIR/xdg-state" "$PROOF_DIR/xdg-cache"
rm -rf "$PROOF_DIR/runs" "$PROOF_DIR/artifacts"
mkdir -p "$PROOF_DIR/runs" "$PROOF_DIR/artifacts" "$PROOF_DIR/tmp" \
  "$PROOF_DIR/xdg-data" "$PROOF_DIR/xdg-state" "$PROOF_DIR/xdg-cache"

cd "$REPO_ROOT"
if ! command -v cargo >/dev/null 2>&1 && [[ -x "$HOME/.cargo/bin/cargo" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

echo "== usage proof =="
echo "repo:      $REPO_ROOT"
echo "opencode:  $OPENCODE_BIN ($("$OPENCODE_BIN" --version 2>/dev/null | head -1))"
echo "isolation: $PROOF_DIR"
echo

TMPDIR="$PROOF_DIR/tmp" \
XDG_DATA_HOME="$PROOF_DIR/xdg-data" \
XDG_STATE_HOME="$PROOF_DIR/xdg-state" \
XDG_CACHE_HOME="$PROOF_DIR/xdg-cache" \
VELA_OPENCODE_BINARY="$OPENCODE_BIN" \
VELA_USAGE_PROOF=1 \
VELA_USAGE_PROOF_DIR="$PROOF_DIR" \
  cargo test -p vela-engine --test usage_proof -- --ignored --nocapture --test-threads=1

echo
echo "artifacts:"
ls -1 "$PROOF_DIR/artifacts" | sed 's/^/  /'
echo
echo "report: $PROOF_DIR/artifacts/report.json"
