"""Rebuild the static Vela Sans faces with fonttools 4.59.1.

GPUI's macOS font selector resolves static faces by their registered weight.
Use the same Inter outlines as the rest of Vela with lighter optical weights
to compensate for bright glyph dilation on a dark background.
"""
from pathlib import Path

from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont

ASSETS = Path(__file__).resolve().parents[1] / "crates" / "vela-ui" / "assets"
for style, weight, optical in [("Regular", 400, 310), ("Medium", 500, 415), ("Bold", 700, 610)]:
    font = TTFont(ASSETS / "opencode-inter.ttf", recalcTimestamp=False)
    instantiateVariableFont(font, {"wght": optical, "opsz": 14}, inplace=True)
    font["OS/2"].usWeightClass = weight
    font["OS/2"].fsSelection &= ~((1 << 5) | (1 << 6))
    if style != "Medium":
        font["OS/2"].fsSelection |= 1 << (5 if style == "Bold" else 6)
    font["head"].macStyle = int(style == "Bold")
    if "STAT" in font:
        del font["STAT"]
    names = font["name"]
    names.names = [n for n in names.names if n.nameID < 16 and n.nameID not in (1, 2, 3, 4, 6)]
    for key, value in {
        1: "Vela Sans Medium" if style == "Medium" else "Vela Sans",
        2: "Bold" if style == "Bold" else "Regular",
        3: f"VelaSans-{style}-{optical}",
        4: f"Vela Sans {style}",
        6: f"VelaSans-{style}",
        16: "Vela Sans",
        17: style,
    }.items():
        names.setName(value, key, 3, 1, 0x409)
    font.save(ASSETS / f"vela-sans-{style.lower()}.ttf")
