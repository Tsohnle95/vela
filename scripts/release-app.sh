#!/usr/bin/env bash
# Build the optimized, double-clickable Vela app for everyday use.
# Usage: scripts/release-app.sh [--verify]
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=scripts/build-env.sh
source scripts/build-env.sh

verify=0
for argument in "$@"; do
  case "$argument" in
    --verify)
      verify=1
      ;;
    -h|--help)
      cat <<'EOF'
Usage: bash scripts/release-app.sh [--verify]

Builds the release binary, packages "Vela Native.app", and reveals it in
Finder. Quit every running Vela window first (Vela Native or Vela Dev), then
drag the app into /Applications (or ~/Applications) and drag it onto the Dock.

--verify runs the full release gate (documentation, Clippy, and tests) before
packaging. It is slower; use it before trusting a build, not after each edit.
EOF
      exit 0
      ;;
    *)
      echo "unknown argument: $argument" >&2
      exit 2
      ;;
  esac
done

cargo_bin="${VELA_CARGO:-$(command -v cargo || true)}"
if [[ -z "$cargo_bin" && -x "$HOME/.cargo/bin/cargo" ]]; then
  cargo_bin="$HOME/.cargo/bin/cargo"
fi
if [[ -z "$cargo_bin" || ! -x "$cargo_bin" ]]; then
  echo "Cargo was not found. Install Rust from rustup or set VELA_CARGO=/path/to/cargo." >&2
  exit 1
fi

if [[ ! -x "$VELA_PREVIEW_ROOT/toolchain/node/bin/node" || ! -f "$VELA_PREVIEW_ROOT/deps/node_modules/vite/bin/vite.js" ]]; then
  echo "Preview tools are missing. Run bash scripts/setup-preview-toolchain.sh first." >&2
  exit 1
fi

opencode_bin="${VELA_OPENCODE_BINARY:-$(command -v opencode || true)}"
if [[ -z "$opencode_bin" && -x "$HOME/.opencode/bin/opencode" ]]; then
  opencode_bin="$HOME/.opencode/bin/opencode"
fi
if [[ -z "$opencode_bin" || ! -x "$opencode_bin" ]]; then
  echo "OpenCode V2 was not found. Put opencode on PATH, install it at ~/.opencode/bin/opencode, or set VELA_OPENCODE_BINARY, then retry." >&2
  exit 1
fi
export VELA_OPENCODE_BINARY="$opencode_bin"

if [[ "$verify" -eq 1 ]]; then
  echo "Running the full release gate…"
  bash scripts/verify.sh --release
else
  echo "Building Vela (release)…"
  "$cargo_bin" build --locked --release -p vela
fi

echo "Packaging Vela Native.app…"
bash scripts/package-macos.sh release

app="$VELA_TARGET_DIR/release/Vela Native.app"
if [[ ! -x "$app/Contents/MacOS/Vela Native" ]]; then
  echo "The packaged app was not found at $app" >&2
  exit 1
fi

echo
echo "Built: $app"
echo "Next: drag it into /Applications (or ~/Applications), then drag the app"
echo "onto the Dock. Quit it with Cmd+Q before building a replacement."
open -R "$app"
