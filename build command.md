# Vela build commands

Two commands cover daily work. Run them from Terminal; the scripts locate
Cargo themselves, so you do not need to edit `PATH`.

## One-time setup

You need macOS with the Xcode Command Line Tools, Rust from rustup, Python 3,
and OpenCode V2. Vela looks for `opencode` on `PATH`, at
`~/.opencode/bin/opencode`, or at `VELA_OPENCODE_BINARY` if you set it.

Install the preview/Sass tooling once, and again whenever you delete the
`build-junk` folder:

```sh
cd "$HOME/code-repositories/vela"
bash scripts/setup-preview-toolchain.sh
```

## Quick check after a change (development build)

Quit the running Vela Dev window with **Cmd+Q**, then run:

```sh
cd "$HOME/code-repositories/vela"
bash scripts/dev-app.sh
```

This rebuilds only what changed in debug mode, packages a disposable app, starts
an isolated OpenCode service, and opens it with the Vela repository as the
workspace. After the first build this usually takes a few seconds.

- Pass another folder to use it as the workspace:
  `bash scripts/dev-app.sh /path/to/repo`
- Test data: `~/Library/Application Support/Vela Dev`. This is separate from
  your real Vela profile, so testing cannot damage it.
- Log: `~/Library/Application Support/Vela Dev/app.log`
- The script will not close Vela for you. That protects unsaved editor work;
  quit with **Cmd+Q** yourself.

The loop is: edit, **Cmd+Q**, run `bash scripts/dev-app.sh` again.

## Complete app for Applications and the Dock (release build)

Quit every running Vela window, then run:

```sh
cd "$HOME/code-repositories/vela"
bash scripts/release-app.sh
```

It builds the optimized release app, creates `Vela Native.app`, and reveals it
in Finder. The first release build can take several minutes; later builds reuse
the cache. Then:

1. Drag **Vela Native.app** into **Applications** (or `~/Applications`).
2. Open it once from **Applications**, then drag it from **Applications** onto
   the Dock.
3. From then on, launch it from the Dock, Launchpad, or Finder like any app.

The release app uses your real profile at
`~/Library/Application Support/vela-native` and your regular OpenCode setup. It
is ad hoc signed for local use, not notarized for distribution, so keep it on
this Mac.

To replace an installed copy: quit it with **Cmd+Q**, run
`bash scripts/release-app.sh` again, then drag the new bundle over the old one
in **Applications** and choose **Replace**.

For the full pre-release gate (documentation links, Clippy, and all tests)
before packaging:

```sh
bash scripts/release-app.sh --verify
```

## If a command stops early

| Message | What to do |
|---|---|
| `Vela Dev is already running` | Quit it with **Cmd+Q**, then rerun `bash scripts/dev-app.sh`. |
| `Close the running Vela app (Vela Native or Vela Dev)` | Quit every Vela window before rebuilding. |
| `Preview tools are missing` | Run `bash scripts/setup-preview-toolchain.sh`, then retry. |
| `OpenCode V2 was not found` | Install OpenCode V2, put it on `PATH`, or set `VELA_OPENCODE_BINARY=/path/to/opencode`. |
| `Cargo was not found` | Install Rust with rustup. The scripts check `~/.cargo/bin` automatically. |

Detailed prerequisites, build output locations, and test commands live in
[Development](docs/development.md).
