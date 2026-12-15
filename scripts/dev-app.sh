#!/usr/bin/env bash
# Launch the native app with a persistent, isolated development profile.
# Usage: scripts/dev-app.sh [workspace]
set -euo pipefail
cd "$(dirname "$0")/.."
repo_root="$(pwd -P)"
# shellcheck source=scripts/build-env.sh
source scripts/build-env.sh

workspace="${1:-}"
if [[ -z "$workspace" && "$PWD" != "/" ]]; then
  workspace="$PWD"
fi
if [[ -n "$workspace" ]]; then
  if [[ ! -d "$workspace" ]]; then
    echo "Workspace is not a directory: $workspace" >&2
    exit 2
  fi
  workspace="$(cd "$workspace" && pwd -P)"
fi

dev_root="${VELA_DEV_HOME:-$HOME/Library/Application Support/Vela Dev}"
config_root="$dev_root/opencode-config"
data_root="$dev_root/opencode-data"
state_root="$dev_root/opencode-state"
profile_root="$dev_root/profile"
mkdir -p "$config_root" "$data_root" "$state_root" "$profile_root"

app="$VELA_TARGET_DIR/debug/Vela Native.app"
binary="$app/Contents/MacOS/Vela Native"
installed_dev="$HOME/Applications/Vela Dev.app/Contents/MacOS/Vela Native"
running=""
for candidate in "$binary" "$installed_dev"; do
  if pgrep -f "$candidate" >/dev/null 2>&1; then
    running="$candidate"
    break
  fi
done
if [[ -n "$running" ]]; then
  echo "Vela Dev is already running ($running)." >&2
  echo "Quit it with Cmd+Q, then run this command again." >&2
  exit 1
fi

cargo_bin="${VELA_CARGO:-$(command -v cargo || true)}"
if [[ -z "$cargo_bin" && -x "$HOME/.cargo/bin/cargo" ]]; then
  cargo_bin="$HOME/.cargo/bin/cargo"
fi
if [[ -z "$cargo_bin" || ! -x "$cargo_bin" ]]; then
  echo "Cargo was not found. Set VELA_CARGO=/path/to/cargo." >&2
  exit 1
fi
echo "Building Vela…"
"$cargo_bin" build -p vela
echo "Packaging Vela Dev…"
bash scripts/package-macos.sh debug

opencode_bin="${VELA_OPENCODE_BINARY:-$(command -v opencode || true)}"
if [[ -z "$opencode_bin" && -x "$HOME/.opencode/bin/opencode" ]]; then
  opencode_bin="$HOME/.opencode/bin/opencode"
fi
if [[ -z "$opencode_bin" || ! -x "$opencode_bin" ]]; then
  echo "OpenCode was not found. Set VELA_OPENCODE_BINARY=/path/to/opencode." >&2
  exit 1
fi

# The launcher uses its own OpenCode service so it cannot attach to the
# production service or reuse its credentials.
port="$(python3 - <<'PY'
import socket
for candidate in range(49380, 49400):
    sock = socket.socket()
    try:
        sock.bind(("127.0.0.1", candidate))
    except OSError:
        continue
    finally:
        sock.close()
    print(candidate)
    break
else:
    raise SystemExit("no free loopback port in 49380-49399")
PY
)"
service_env=(
  env
  "XDG_CONFIG_HOME=$config_root"
  "XDG_DATA_HOME=$data_root"
  "XDG_STATE_HOME=$state_root"
  "$opencode_bin"
)
"${service_env[@]}" service stop >/dev/null 2>&1 || true
"${service_env[@]}" service set port "$port" >/dev/null

log="$dev_root/app.log"
: > "$log"
launch_env=(
  env
  "HOME=$HOME"
  "VELA_DATA_DIR=$profile_root"
  "VELA_SKIP_LEGACY_IMPORT=1"
  "VELA_OPENCODE_BINARY=$opencode_bin"
  "XDG_CONFIG_HOME=$config_root"
  "XDG_DATA_HOME=$data_root"
  "XDG_STATE_HOME=$state_root"
  "VELA_QUIT_ON_CLOSE=1"
)
args=()
if [[ -n "$workspace" ]]; then
  args+=(--workspace "$workspace")
fi
# Launch through LaunchServices rather than exec'ing the Mach-O directly.
# A bare binary has no bundle identity, so macOS draws the generic application
# icon in the Dock no matter what CFBundleIconFile says. The installed bundle
# carries the same binary, its LSEnvironment (so the profile is unchanged) and
# the icon.
bash scripts/install-dev-app.sh >/dev/null 2>&1 || true
installed_app="$HOME/Applications/Vela Dev.app"
open_env=()
if [[ -n "${VELA_WINDOW_SCREEN:-}" ]]; then
  open_env+=(--env "VELA_WINDOW_SCREEN=$VELA_WINDOW_SCREEN")
fi
if [[ ${#open_env[@]} -gt 0 ]]; then
  open -n "${open_env[@]}" "$installed_app" --args "${args[@]}"
else
  open -n "$installed_app" --args "${args[@]}"
fi
pid=""
for _ in $(seq 1 40); do
  pid="$(pgrep -f "$installed_dev" | head -1 || true)"
  [[ -n "$pid" ]] && break
  sleep 0.25
done
if [[ -z "$pid" ]]; then
  if pgrep -f "$binary" >/dev/null 2>&1 || pgrep -f "$installed_dev" >/dev/null 2>&1; then
    echo "A Vela window was already running, so this launch was forwarded to it." >&2
    echo "That window may not include your latest build. Quit it with Cmd+Q, then run this command again." >&2
    exit 1
  fi
  echo "Vela Dev exited during startup. Last log lines:" >&2
  tail -20 "$log" >&2
  exit 1
fi
echo "Vela Dev is running (pid $pid)."
echo "Profile: $dev_root"
echo "Log: $log"
echo "Quit with Cmd+Q, then run this command again to test your next change."
