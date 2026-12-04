#!/usr/bin/env python3
"""Measure Vela's launch from process spawn to the first drawn frame.

The app writes a JSON document at `VELA_STARTUP_OUT` after the first frame.
This harness starts the app with an isolated profile, waits for that document,
and reports the wall time from spawn plus the app's internal marks.

Examples:
    python3 scripts/bench-startup.py --build --runs 10
    python3 scripts/bench-startup.py --stack open --runs 5
    python3 scripts/bench-startup.py --real-opencode --runs 5

By default the harness points VELA_OPENCODE_BINARY at a stub that fails
immediately. That isolates app startup from the OpenCode service; use
--real-opencode when measuring connection readiness.

Results are machine- and load-sensitive. Compare runs on the same machine and
prefer the minimum/p50 over a single launch.
"""

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BENCH_BUNDLE = Path(tempfile.gettempdir()) / "vela-startup-bench-bundle"


def cargo() -> str:
    configured = os.environ.get("VELA_CARGO")
    if configured:
        return configured
    found = shutil.which("cargo")
    if found:
        return found
    fallback = Path.home() / ".cargo" / "bin" / "cargo"
    if fallback.is_file():
        return str(fallback)
    raise SystemExit("cargo not found; install rustup or set VELA_CARGO")


def target_dir() -> Path:
    for name in ("VELA_TARGET_DIR", "CARGO_TARGET_DIR"):
        value = os.environ.get(name)
        if value:
            return Path(value)
    return ROOT.parent / "build-junk" / "vela-target"


def build_release() -> None:
    env = dict(os.environ)
    env.setdefault("CARGO_TARGET_DIR", str(target_dir()))
    print("building release app…", file=sys.stderr)
    subprocess.run(
        [cargo(), "build", "--locked", "--release", "-p", "vela"],
        cwd=ROOT,
        env=env,
        check=True,
    )


def make_bench_bundle(directory: Path, binary: Path) -> Path:
    """Build a throwaway bundle so `open` exercises LaunchServices without
    touching the installed Vela app or requiring it to be closed."""
    bundle = BENCH_BUNDLE / "Vela Startup Bench.app"
    shutil.rmtree(BENCH_BUNDLE, ignore_errors=True)
    macos = bundle / "Contents" / "MacOS"
    resources = bundle / "Contents" / "Resources"
    macos.mkdir(parents=True)
    resources.mkdir(parents=True)
    executable = macos / "Vela Startup Bench"
    shutil.copy2(binary, executable)
    executable.chmod(0o755)
    (bundle / "Contents" / "Info.plist").write_text(
        """<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.vela.startup-bench</string>
  <key>CFBundleName</key><string>Vela Startup Bench</string>
  <key>CFBundleDisplayName</key><string>Vela Startup Bench</string>
  <key>CFBundleExecutable</key><string>Vela Startup Bench</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
"""
    )
    subprocess.run(
        ["codesign", "--force", "--deep", "--sign", "-", str(bundle)],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return bundle


def stub_opencode(directory: Path) -> Path:
    path = directory / "opencode-stub"
    path.write_text(
        "#!/bin/sh\n"
        'if [ "$1" = "--version" ]; then echo "2.0.0"; exit 0; fi\n'
        "exit 1\n"
    )
    path.chmod(0o755)
    return path


def nearest_rank(values, percentile):
    if not values:
        return None
    ordered = sorted(values)
    index = max(0, min(len(ordered) - 1, int(round((percentile / 100.0) * (len(ordered) - 1)))))
    return ordered[index]


def summarize(values):
    if not values:
        return {"min": None, "p50": None, "max": None}
    return {
        "min": round(min(values), 1),
        "p50": round(nearest_rank(values, 50), 1),
        "max": round(max(values), 1),
    }


def remove_if_present(path: Path) -> None:
    try:
        path.unlink()
    except FileNotFoundError:
        pass


def stop_app(pid: int) -> None:
    try:
        os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    deadline = time.time() + 5
    while time.time() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.02)
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def run_once(args, env, root, index):
    marker = root / f"startup-{index}.json"
    remove_if_present(marker)
    remove_if_present(root / f"startup-{index}.json.menus")
    remove_if_present(root / f"startup-{index}.json.connection_ready")
    (root / "profile" / "instance.sock").unlink(missing_ok=True)
    env = dict(env)
    env["VELA_STARTUP_OUT"] = str(marker)
    env["VELA_STARTUP_TAG"] = f"{args.label or 'run'}-{index}"
    log = root / f"app-{index}.log"
    started = time.time_ns()
    with open(log, "wb") as output:
        if args.stack == "open":
            command = [
                "open",
                "--env",
                f"VELA_DATA_DIR={env['VELA_DATA_DIR']}",
                "--env",
                f"VELA_SKIP_LEGACY_IMPORT={env['VELA_SKIP_LEGACY_IMPORT']}",
                "--env",
                f"VELA_OPENCODE_BINARY={env['VELA_OPENCODE_BINARY']}",
                "--env",
                f"XDG_CONFIG_HOME={env['XDG_CONFIG_HOME']}",
                "--env",
                f"XDG_DATA_HOME={env['XDG_DATA_HOME']}",
                "--env",
                f"XDG_STATE_HOME={env['XDG_STATE_HOME']}",
                "--env",
                "VELA_QUIT_ON_CLOSE=1",
                "--env",
                "VELA_WINDOW_SCREEN=non-main",
                "--env",
                f"VELA_WINDOW_SIZE={args.size}",
                "--env",
                f"VELA_STARTUP_OUT={marker}",
                "--env",
                f"VELA_STARTUP_TAG={env['VELA_STARTUP_TAG']}",
                args.bundle,
                "--args",
                "--workspace",
                env["VELA_BENCH_WORKSPACE"],
            ]
            process = subprocess.Popen(command, stdout=output, stderr=subprocess.STDOUT)
        else:
            process = subprocess.Popen(
                [args.binary, "--workspace", env["VELA_BENCH_WORKSPACE"]],
                env=env,
                stdout=output,
                stderr=subprocess.STDOUT,
            )
    deadline = started + args.timeout * 1_000_000_000
    document = None
    observed = None
    while time.time_ns() < deadline:
        if marker.exists():
            try:
                document = json.loads(marker.read_text())
            except json.JSONDecodeError:
                pass
            if document is not None:
                observed = time.time_ns()
                break
        if args.stack == "direct" and process.poll() is not None:
            break
        time.sleep(0.002)
    if document is None:
        if args.stack == "open":
            process.wait(timeout=5)
        else:
            process.kill()
            process.wait()
        return {"run": index, "error": "no startup document", "log": str(log)}
    if args.stack == "open":
        process.wait(timeout=5)
    pid = document.get("pid", process.pid)
    ready_document = None
    if args.ready:
        ready_marker = root / f"startup-{index}.json.connection_ready"
        ready_deadline = time.time() + args.timeout
        while time.time() < ready_deadline:
            if ready_marker.exists():
                try:
                    ready_document = json.loads(ready_marker.read_text())
                except json.JSONDecodeError:
                    pass
                if ready_document is not None:
                    break
            time.sleep(0.002)
    app_frame_ms = None
    app_frame_cpu_ms = None
    marks = {}
    marks_cpu = {}
    for mark in document.get("marks", []):
        marks[mark["name"]] = mark["ms"]
        if "cpu_ms" in mark:
            marks_cpu[mark["name"]] = mark["cpu_ms"]
        if mark["name"] == "open_window_return":
            app_frame_ms = mark["ms"]
            app_frame_cpu_ms = mark.get("cpu_ms")
    result = {
        "run": index,
        "pid": pid,
        "pre_main_ms": round(document.get("started_unix_ms", 0) - started / 1e6, 1),
        "app_first_frame_ms": round(app_frame_ms, 1) if app_frame_ms is not None else None,
        "app_first_frame_cpu_ms": round(app_frame_cpu_ms, 1) if app_frame_cpu_ms is not None else None,
        "elapsed_cpu_ms": round(document.get("elapsed_cpu_ms", 0), 1),
        "connection_ready_ms": round(ready_document.get("connection_ready_ms", 0), 1) if ready_document else None,
        "from_launch_ms": round((observed - started) / 1e6, 1) if observed else None,
        "marks": marks,
        "marks_cpu": marks_cpu,
    }
    stop_app(pid)
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--runs", type=int, default=8, help="measured launches (default 8)")
    parser.add_argument("--warmup", type=int, default=1, help="discarded launches (default 1)")
    parser.add_argument("--build", action="store_true", help="build the release binary first")
    parser.add_argument("--stack", choices=("direct", "open"), default="direct", help="launch the binary or the app bundle")
    parser.add_argument("--binary", default=str(target_dir() / "release" / "vela"))
    parser.add_argument("--bundle", help="existing app bundle for --stack open (default: a throwaway bundle)")
    parser.add_argument("--workspace", help="workspace passed to the app (default: temp fixture)")
    parser.add_argument("--real-opencode", action="store_true", help="use the installed opencode instead of a stub")
    parser.add_argument("--ready", action="store_true", help="also wait for the OpenCode connection-ready document")
    parser.add_argument("--timeout", type=float, default=15.0, help="seconds to wait for the first frame")
    parser.add_argument("--size", default="1280x800", help="window size for the measured launch (default 1280x800)")
    parser.add_argument("--label", default="", help="tag stored in each startup document")
    parser.add_argument("--out", help="write raw results as JSON")
    args = parser.parse_args()

    if args.ready and not args.real_opencode:
        raise SystemExit("--ready needs --real-opencode; the stub never connects")

    if args.build:
        build_release()
    if not Path(args.binary).is_file():
        raise SystemExit(f"binary not found: {args.binary}; run with --build")
    args.binary = str(Path(args.binary).resolve())

    root = Path(tempfile.mkdtemp(prefix="vela-bench-startup-"))
    for name in ("profile", "oc-config", "oc-data", "oc-state", "workspace", "bin"):
        (root / name).mkdir()
    (root / "workspace" / "README.md").write_text("# startup fixture\n")
    if args.stack == "open":
        if args.bundle:
            if not Path(args.bundle).is_dir():
                raise SystemExit(f"bundle not found: {args.bundle}")
            bundle = Path(args.bundle).resolve()
        else:
            bundle = make_bench_bundle(root, Path(args.binary))
        args.bundle = str(bundle) if bundle else None
    else:
        bundle = None
        args.bundle = None

    workspace = Path(args.workspace or (root / "workspace")).resolve()
    if not workspace.is_dir():
        raise SystemExit(f"workspace not found: {workspace}")

    opener = shutil.which("opencode") or str(Path.home() / ".opencode" / "bin" / "opencode")
    if args.real_opencode:
        opencode = opener
    else:
        opencode = str(stub_opencode(root))
    env = dict(os.environ)
    env.update(
        {
            "VELA_DATA_DIR": str(root / "profile"),
            "VELA_SKIP_LEGACY_IMPORT": "1",
            "VELA_OPENCODE_BINARY": opencode,
            "XDG_CONFIG_HOME": str(root / "oc-config"),
            "XDG_DATA_HOME": str(root / "oc-data"),
            "XDG_STATE_HOME": str(root / "oc-state"),
            "VELA_QUIT_ON_CLOSE": "1",
            "VELA_WINDOW_SCREEN": "non-main",
            "VELA_WINDOW_SIZE": args.size,
            "VELA_BENCH_WORKSPACE": str(workspace),
        }
    )

    results = []
    warmups = []
    for index in range(args.warmup + args.runs):
        result = run_once(args, env, root, index)
        if index < args.warmup:
            print(f"warmup {index}: {result.get('from_launch_ms', result.get('error'))} ms", file=sys.stderr)
            if "pid" in result:
                stop_app(result["pid"])
            warmups.append(result)
            continue
        results.append(result)
        status = result.get("error") or f"{result['from_launch_ms']} ms"
        print(f"run {index - args.warmup}: {status}", file=sys.stderr)

    if args.real_opencode:
        subprocess.run(
            [opencode, "service", "stop"],
            env={**os.environ, "XDG_CONFIG_HOME": env["XDG_CONFIG_HOME"], "XDG_DATA_HOME": env["XDG_DATA_HOME"], "XDG_STATE_HOME": env["XDG_STATE_HOME"]},
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    successful = [result for result in results if "error" not in result]
    report = {
        "stack": args.stack,
        "binary": args.binary if args.stack == "direct" else args.bundle,
        "workspace": str(workspace),
        "opencode": "real" if args.real_opencode else "stub",
        "runs": len(successful),
        "cold": warmups[0] if warmups else None,
        "from_launch_ms": summarize([result["from_launch_ms"] for result in successful]),
        "app_first_frame_ms": summarize(
            [result["app_first_frame_ms"] for result in successful if result.get("app_first_frame_ms") is not None]
        ),
        "app_first_frame_cpu_ms": summarize(
            [result["app_first_frame_cpu_ms"] for result in successful if result.get("app_first_frame_cpu_ms") is not None]
        ),
        "connection_ready_ms": summarize(
            [result["connection_ready_ms"] for result in successful if result.get("connection_ready_ms") is not None]
        ),
        "pre_main_ms": summarize([result["pre_main_ms"] for result in successful]),
        "raw": results,
    }
    print(json.dumps({key: value for key, value in report.items() if key not in ("raw", "cold")}, indent=2))
    if args.out:
        Path(args.out).write_text(json.dumps(report, indent=2))
    return 0 if successful else 1


if __name__ == "__main__":
    raise SystemExit(main())
