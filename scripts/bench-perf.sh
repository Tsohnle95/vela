#!/usr/bin/env bash
# Reproducible native performance benchmark: session switching and transcript
# scrolling. One release build, one run, one JSON report.
#
# Usage:
#   VELA_PERF_OUT=/tmp/vela-perf.json bash scripts/bench-perf.sh
#
# Optional:
#   VELA_PERF_CADENCE_MS=100     switch cadence (10 switches/s by default)
#   VELA_PERF_SWITCHES=100       measured switches (minimum 100 by default)
#   VELA_PERF_SCROLL_FRAMES=120  wheel frames per region
#   VELA_PERF_SCROLL_DELTA=48    pixels per wheel frame
#   VELA_PERF_TARGET_HZ=120      dropped-frame reference
#   VELA_PERF_OPEN_BUDGET_MS=250 time-to-first-correct-frame budget
#
# The fixture is synthetic and disposable: a loopback HTTP server, a temp
# profile and a stub opencode binary. No production profile or database is read.
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=scripts/build-env.sh
source scripts/build-env.sh

: "${VELA_PERF_OUT:?export VELA_PERF_OUT=/path/to/vela-perf.json}"

export PATH="$HOME/.cargo/bin:$PATH"
export VELA_SKIP_LEGACY_IMPORT=1
export VELA_NAV_OUT=
export VELA_NAV_IDS=
# Isolate every XDG/data root even though the fixture passes explicit paths.
run_root="$(mktemp -d "${TMPDIR:-/tmp}/vela-perf.XXXXXX")"
export XDG_DATA_HOME="$run_root/xdg-data"
export XDG_CONFIG_HOME="$run_root/xdg-config"
export XDG_CACHE_HOME="$run_root/xdg-cache"
export XDG_STATE_HOME="$run_root/xdg-state"
export VELA_DATA_DIR="$run_root/data"
mkdir -p "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME" "$VELA_DATA_DIR"
trap 'rm -rf "$run_root"' EXIT

export VELA_PERF_GIT_HEAD="$(git rev-parse HEAD)"
export VELA_PERF_GIT_DIRTY="$(git status --short | wc -l | tr -d ' ')"
# Measured windows never appear on the user's primary display.
export VELA_WINDOW_SCREEN="non-main"
mkdir -p "$(dirname "$VELA_PERF_OUT")"

echo "vela perf: building release example (target dir: $VELA_TARGET_DIR)"
cargo build --release -p vela-ui --features perf-bench --example perf-bench

echo "vela perf: running (cadence ${VELA_PERF_CADENCE_MS:-100} ms, switches ${VELA_PERF_SWITCHES:-100})"
"$VELA_TARGET_DIR/release/examples/perf-bench"

if [[ ! -s "$VELA_PERF_OUT" ]]; then
  echo "vela perf: benchmark did not write $VELA_PERF_OUT" >&2
  exit 1
fi

python3 - "$VELA_PERF_OUT" "${VELA_PERF_OPEN_BUDGET_MS:-250}" <<'PY'
import json, sys

path, open_budget = sys.argv[1], float(sys.argv[2])
report = json.load(open(path))
if "error" in report:
    print(f"vela perf: benchmark error: {report['error']}")
    sys.exit(1)

git = report.get("git", {})
env = report.get("environment", {})
fix = report.get("fixture", {})
sw = report["switch"]
sc = report["scroll"]
frame = sw["input_to_correct_frame_ms"]
commit = sw["input_to_commit_ms"]
cadence = sw["cadence_ms"]
target_hz = env.get("target_hz", 120.0)
regions = sc["regions"]
observed = [r["observed_frame_hz"] for r in regions if r.get("observed_frame_hz")]
drops = sum(r.get("dropped_frames_target_hz", 0) for r in regions)
slow = sum(r.get("slow_frames", 0) for r in regions)
scroll_intervals = [r["interval_ms"] for r in regions if r["interval_ms"].get("count")]
region_p95 = max((s.get("p95_ms", 0.0) for s in scroll_intervals), default=0.0)
region_max = max((s.get("max_ms", 0.0) for s in scroll_intervals), default=0.0)

print("")
print(f"vela perf report: {path}")
print(f"  git            {str(git.get('head'))[:12]}  dirty files {git.get('dirty_files')}")
print(f"  window         {env.get('window_width')}x{env.get('window_height')}  "
      f"appearance {env.get('appearance')}  reduced-motion {env.get('reduced_motion')}")
print(f"  fixture        {len(fix.get('switch_sessions', []))} sessions x "
      f"{fix['switch_sessions'][0]['messages']} messages / {fix['switch_sessions'][0]['blocks']} blocks; "
      f"massive {fix['massive']['messages']} messages / {fix['massive']['blocks']} blocks")
print("  switch")
print(f"    cadence        {cadence:.1f} ms  ({1000.0 / cadence:.2f} switches/s) x {sw['count']}")
print(f"    input->commit  p50 {commit.get('p50_ms', 0):.2f}  p95 {commit.get('p95_ms', 0):.2f}  "
      f"max {commit.get('max_ms', 0):.2f} ms")
print(f"    input->frame   p50 {frame.get('p50_ms', 0):.2f}  p95 {frame.get('p95_ms', 0):.2f}  "
      f"max {frame.get('max_ms', 0):.2f} ms")
print(f"    missed         {sw['missed_switches']}   stale-content frames {sw['stale_content_frames']}   "
      f"unmapped {sw['unmapped_commits']}")
print(f"    draw work      p50 {sw['frame_draw_ms'].get('p50_ms', 0):.2f}  "
      f"p95 {sw['frame_draw_ms'].get('p95_ms', 0):.2f} ms")
print("  scroll")
for region in regions:
    interval = region["interval_ms"]
    input = region.get("input_to_frame_ms", {})
    print(f"    {region['name']:<7} {region['direction']:<4} {region['frames']} frames  "
          f"p50 {interval.get('p50_ms', 0):.2f}  p95 {interval.get('p95_ms', 0):.2f}  "
          f"max {interval.get('max_ms', 0):.2f} ms  dropped {region['dropped_frames_target_hz']}")
    print(f"            input->frame p50 {input.get('p50_ms', 0):.2f}  "
          f"p95 {input.get('p95_ms', 0):.2f}  max {input.get('max_ms', 0):.2f} ms  "
          f"deferred {region.get('deferred_inputs', 0)}  "
          f"lag@input-end {region.get('input_end_lag_px', 0):.0f} px  "
          f"tail {region.get('settle_frames', 0)} frames / {region.get('settle_px', 0):.0f} px")
print(f"    open           correct frame {sc['open'].get('input_to_correct_frame_ms', 0):.2f} ms "
      f"(commit {sc['open'].get('input_to_commit_ms', 0):.2f} ms, mapped {sc['open']['frame_mapped']})")
print(f"    display        observed ~{max(observed, default=0):.1f} Hz (target {target_hz:.0f} Hz)")
print("")

ok = True
def check(label, passed, detail):
    global ok
    ok = ok and passed
    print(f"  [{'PASS' if passed else 'FAIL'}] {label}: {detail}")

check("switch rate", cadence <= 100.0 + 1e-9, f"{1000.0 / cadence:.2f}/s")
check("switch landed", sw["missed_switches"] == 0, f"{sw['missed_switches']} missed")
check("switch content", sw["stale_content_frames"] == 0, f"{sw['stale_content_frames']} stale frames")
check("switch frame budget", frame.get("p95_ms", 1e9) <= cadence,
      f"p95 {frame.get('p95_ms', 0):.2f} ms <= {cadence:.0f} ms")
check("scroll open budget", sc["open"].get("input_to_correct_frame_ms", 1e9) <= open_budget,
      f"{sc['open'].get('input_to_correct_frame_ms', 0):.2f} ms <= {open_budget:.0f} ms")
if max(observed, default=0) < 90.0:
    print(f"  [SKIP] scroll dropped frames: display observed ~{max(observed, default=0):.1f} Hz; "
          f"a 120 Hz drop count is not meaningful in this environment")
else:
    check("scroll frames", drops == 0 and slow == 0,
          f"{drops} dropped slots, {slow} slow frames (<= {target_hz:.0f} Hz)")
one_frame = 1000.0 / target_hz
latencies = [r.get("input_to_frame_ms", {}).get("p95_ms", 1e9) for r in regions
             if r.get("input_to_frame_ms", {}).get("count")]
if latencies:
    check("wheel input->frame", max(latencies) <= one_frame,
          f"p95 {max(latencies):.2f} ms <= one {one_frame:.2f} ms frame")
    deferred = sum(r.get("deferred_inputs", 0) for r in regions)
    tails = sum(r.get("settle_frames", 0) for r in regions)
    check("wheel settles with input", deferred == 0 and tails == 0,
          f"{deferred} deferred events, {tails} post-input moving frames")
print("")
print(f"verdict: {'PASS' if ok else 'FAIL'}")
sys.exit(0 if ok else 2)
PY
