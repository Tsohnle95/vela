#!/usr/bin/env python3
"""Snapshot Vela's file glyphs and filename rules; no reference runtime dependency."""
import hashlib
import json
import re
from pathlib import Path
import argparse
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("reference", type=Path)
args = parser.parse_args()
base = args.reference / "src/renderer/src"
source = (base / "components/file-glyphs.ts").read_text()
foundation = (base / "styles/_foundation.scss").read_text()

def record(name, text=source):
    body = re.search(r"(?:export )?const " + name + r"[^=]*= \{(.*?)\n\};", text, re.S).group(1)
    return {quoted or plain: value for quoted, plain, value in
            re.findall(r'(?:"([^"]+)"|(\w+))\s*:\s*"([^"]+)"', body)}

glyphs = dict(re.findall(r'^  "([^"]+)": `([^`]+)`', source, re.M))
assert glyphs and "default" in glyphs
# The archived reference mis-keys its HTML entry to a hash glyph, which the
# extension map then paints on every `.html` row. The archive is read-only, so
# the corrected sheet-with-brackets asset lives here and is re-applied on every
# regeneration instead of being silently reverted.
GLYPH_OVERRIDES = {
    "html": (
        '<path fill="currentColor" d="M8 4a3 3 0 0 0 3 3h3v5.5a2.5 2.5 0 0 1-2.5 2.5h-7'
        'A2.5 2.5 0 0 1 2 12.5v-9A2.5 2.5 0 0 1 4.5 1H8z" class="bg" opacity=".2"/> '
        '<path fill="currentColor" d="M9.5 1a.5.5 0 0 1 .354.146l4 4A.5.5 0 0 1 14 5.5V6h-3'
        'a2 2 0 0 1-2-2V1z" class="fg"/> '
        '<path fill="currentColor" d="M6.452 7.029L3.956 9.400L6.452 11.771A 0.650 0.650 0 0 1 '
        '7.348 10.829L5.844 9.400L7.348 7.971A 0.650 0.650 0 0 1 6.452 7.029Z"/> '
        '<path fill="currentColor" d="M8.652 7.971L10.156 9.400L8.652 10.829A 0.650 0.650 0 0 1 '
        '9.548 11.771L12.044 9.400L9.548 7.029A 0.650 0.650 0 0 1 8.652 7.971Z"/>'
    ),
}
glyphs.update(GLYPH_OVERRIDES)
contains = re.search(r"const BY_NAME_CONTAINS[^=]*= \[(.*?)\n\];", source, re.S).group(1)
data = {
    "source_sha256": hashlib.sha256(source.encode()).hexdigest(),
    "tab_source_sha256": hashlib.sha256((base / "components/FileIcons.tsx").read_bytes()).hexdigest(),
    "glyphs": {name: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">' + body + '</svg>'
               for name, body in glyphs.items()},
    "exact": record("BY_FILE_NAME"),
    "contains": re.findall(r'\["([^"]+)", "([^"]+)"\]', contains),
    "extensions": record("BY_FILE_EXTENSION"),
    "colors": record("TREE_ICON_COLOR"),
    "palette": dict(re.findall(r'--trees-icon-([\w]+):\s*(#[0-9a-fA-F]+);', foundation)),
    "tab_rules": record("FILE_GLYPHS", (base / "components/FileIcons.tsx").read_text()),
    "tab_glyphs": json.loads(subprocess.check_output([
        "node", str(Path(__file__).with_name("reference-tab-icons.cjs")), str(args.reference)
    ])),
}
assigned = set(data["exact"].values()) | set(data["extensions"].values()) | {v for _, v in data["contains"]}
assert assigned <= glyphs.keys(), assigned - glyphs.keys()
destination = Path(__file__).resolve().parent.parent / "crates/vela-ui/assets/tree-icons.json"
destination.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")
print(f"Captured {len(glyphs)} original glyphs and all filename rules.")
