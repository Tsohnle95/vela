#!/usr/bin/env bash
# Create a distinct local app bundle so accessibility and screenshot tooling can
# address the native app without confusing it with the original Vela process.
set -euo pipefail
cd "$(dirname "$0")/.."
repo_root="$(pwd -P)"
# shellcheck source=scripts/build-env.sh
source scripts/build-env.sh
profile="${1:-release}"
case "$profile" in debug|release) ;; *) echo "usage: $0 [debug|release] [--comparison]" >&2; exit 2 ;; esac
name="Vela Native"
identifier="dev.vela.native"
if [[ "${2:-}" == --comparison ]]; then name="Vela Native QA"; identifier="dev.vela.native.parity"; fi
bundle="$VELA_TARGET_DIR/$profile/$name.app"
python3 - "$name" <<'PY'
import subprocess,sys
from pathlib import Path
name=sys.argv[1]
processes=subprocess.run(['ps','-axo','comm='],check=True,capture_output=True,text=True).stdout
if any(Path(line.strip()).name==name for line in processes.splitlines()):
 raise SystemExit('Close the running Vela app (Vela Native or Vela Dev), then try again.')
PY
# A release bundle is launched from Finder/Dock, where PATH does not include the
# user's shell setup. Bake the OpenCode location into the bundle so the agent
# can start without a terminal environment.
opencode_bin=""
if [[ "$profile" == release ]]; then
  opencode_bin="${VELA_OPENCODE_BINARY:-$(command -v opencode || true)}"
  if [[ -z "$opencode_bin" && -x "$HOME/.opencode/bin/opencode" ]]; then
    opencode_bin="$HOME/.opencode/bin/opencode"
  fi
  if [[ -z "$opencode_bin" || ! -x "$opencode_bin" ]]; then
    echo 'OpenCode V2 was not found. Put opencode on PATH, install it at ~/.opencode/bin/opencode, or set VELA_OPENCODE_BINARY, then rebuild.' >&2
    exit 1
  fi
  opencode_bin="$(cd "$(dirname "$opencode_bin")" && pwd -P)/$(basename "$opencode_bin")"
fi
if [[ ! -x "$VELA_PREVIEW_ROOT/toolchain/node/bin/node" || ! -f "$VELA_PREVIEW_ROOT/deps/node_modules/vite/bin/vite.js" ]]; then
  echo 'Preview tools are missing. Run bash scripts/setup-preview-toolchain.sh first.' >&2
  exit 1
fi
mkdir -p "$bundle/Contents/MacOS"
cp "$VELA_TARGET_DIR/$profile/vela" "$bundle/Contents/MacOS/.$name.$$"
mv "$bundle/Contents/MacOS/.$name.$$" "$bundle/Contents/MacOS/$name"
if [[ "$profile" == release ]]; then
  # Local symbols are dead weight at launch and in the bundle. Strip a copy of
  # the build artifact, never target/$profile/vela, then sign the result below.
  strip -x "$bundle/Contents/MacOS/$name"
fi
python3 - "$bundle" <<'PY'
import hashlib,os,shutil,sys,tempfile
from pathlib import Path
bundle=Path(sys.argv[1]);resources=bundle/'Contents/Resources';resources.mkdir(exist_ok=True)
preview=Path(os.environ['VELA_PREVIEW_ROOT'])
destination=resources/'preview';node=preview/'toolchain/node';deps=preview/'deps';packages=Path('tools/preview')
digest=hashlib.sha256()
inputs=[node/'bin/node',node/'LICENSE',packages/'package.json',packages/'package-lock.json']
helpers=['sass-plan.mjs','sass-compile.mjs']
inputs += [packages/name for name in helpers]
inputs+=sorted((deps/'node_modules').rglob('*'))
for path in inputs:
 if path.is_symlink():content=b'link:'+os.readlink(path).encode()
 elif path.is_file():content=path.read_bytes()
 else:continue
 for value in (str(path).encode(),content):digest.update(len(value).to_bytes(8,'big'));digest.update(value)
stamp=digest.hexdigest()
marker=destination/'.vela-preview-stamp'
if marker.exists() and marker.read_text().strip()==stamp:
 print('Preview resources are current.')
 raise SystemExit(0)
if destination.exists() and not marker.is_file():raise SystemExit('Refusing to replace unrecognized preview resources.')
stage=Path(tempfile.mkdtemp(prefix='.preview-stage-',dir=resources))
try:
 (stage/'node/bin').mkdir(parents=True)
 shutil.copy2(node/'bin/node',stage/'node/bin/node')
 shutil.copy2(node/'LICENSE',stage/'node/LICENSE')
 shutil.copytree(deps/'node_modules',stage/'node_modules')
 for name in ('package.json','package-lock.json',*helpers):shutil.copy2(packages/name,stage/name)
 (stage/'.vela-preview-stamp').write_text(stamp+'\n')
 backup=resources/('.preview-previous-'+str(os.getpid()))
 if destination.exists():destination.rename(backup)
 stage.rename(destination)
 if backup.exists():shutil.rmtree(backup)
 print('Packaged pinned Node/Vite/Sass preview resources.')
finally:
 if stage.exists():shutil.rmtree(stage)
PY
mkdir -p "$bundle/Contents/Resources/third-party/chromium"
cp crates/vela-ui/assets/chromium/LICENSE "$bundle/Contents/Resources/third-party/chromium/LICENSE"
cp crates/vela-ui/assets/chromium/source.json "$bundle/Contents/Resources/third-party/chromium/source.json"
cat > "$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>$identifier</string>
  <key>CFBundleName</key><string>$name</string>
  <key>CFBundleDisplayName</key><string>$name</string>
  <key>CFBundleExecutable</key><string>$name</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>CFBundleDocumentTypes</key><array><dict>
    <key>CFBundleTypeName</key><string>Vela Workspace or File</string>
    <key>CFBundleTypeRole</key><string>Editor</string>
    <key>LSHandlerRank</key><string>Alternate</string>
    <key>LSItemContentTypes</key><array>
      <string>public.folder</string>
      <string>public.data</string>
      <string>public.item</string>
    </array>
  </dict></array>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
if [[ "$profile" == release ]]; then
  /usr/libexec/PlistBuddy -c 'Add :LSEnvironment dict' "$bundle/Contents/Info.plist"
  /usr/libexec/PlistBuddy -c "Add :LSEnvironment:VELA_OPENCODE_BINARY string $opencode_bin" "$bundle/Contents/Info.plist"
fi

# Vela's own icon; the archived Electron icon is only a fallback. Every profile
# gets it: the dev build is launched from its bundle, so an icon only in the
# installed copy leaves the Dock showing the generic application.
icon_source="$repo_root/apps/vela/resources/icon.png"
if [[ ! -f "$icon_source" ]]; then
  icon_source="$repo_root/archive/vela-electron/resources/icon.png"
fi
if [[ -f "$icon_source" ]]; then
  icon_tmp="$(mktemp -d)"
  iconset="$icon_tmp/Vela.iconset"
  mkdir -p "$iconset"
  for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$icon_source" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$icon_source" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
  done
  iconutil -c icns "$iconset" -o "$bundle/Contents/Resources/icon.icns"
  rm -rf "$icon_tmp"
  /usr/libexec/PlistBuddy -c 'Add :CFBundleIconFile string icon.icns' "$bundle/Contents/Info.plist" 2>/dev/null || \
    /usr/libexec/PlistBuddy -c 'Set :CFBundleIconFile icon.icns' "$bundle/Contents/Info.plist" >/dev/null
fi
codesign --force --deep --sign - "$bundle"
printf '%s\n' "$bundle"
