"""Builds the LiteHands app icon set from the chosen tile (Ryan 2026-12-17:
the ChatGPT regeneration of option D, "Use that one").

    python scripts/make_icons.py [crop]

Source: assets/icon/litehands-icon-d-v1.png (1254x1254, "LITE HANDS" text along
the bottom). Writes:
  assets/icon/litehands-emblem.png   the hexagon emblem alone, square, 1024
  assets/icon/litehands-1024.png     the full tile, 1024 (tauri icon input)
then runs `cargo tauri icon` on the full tile and rewrites the small sizes
from the emblem: 16, 24 and 32 px in icon.ico, and 32x32.png. At those
sizes the text is unreadable, so they show the emblem only, as LiteImage's
.ico does at 16 px. 48 px and up keep the full tile.

`crop` = "l,t,r,b" in source pixels overrides the emblem box.
"""

import subprocess
import sys
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "assets" / "icon" / "litehands-icon-d-v1.png"
ICONS = ROOT / "app" / "src-tauri" / "icons"
EMBLEM_BOX = (215, 5, 1045, 835)  # the hexagon and its corner studs, measured on the 1254 source


def main() -> None:
    box = tuple(int(v) for v in sys.argv[1].split(",")) if len(sys.argv) > 1 else EMBLEM_BOX
    src = Image.open(SRC).convert("RGBA")
    emblem = src.crop(box).resize((1024, 1024), Image.LANCZOS)
    emblem.save(ROOT / "assets" / "icon" / "litehands-emblem.png")
    full = src.resize((1024, 1024), Image.LANCZOS)
    full.save(ROOT / "assets" / "icon" / "litehands-1024.png")

    subprocess.run(["cargo", "tauri", "icon", str(ROOT / "assets" / "icon" / "litehands-1024.png")],
                   cwd=ROOT / "app" / "src-tauri", check=True, capture_output=True)

    small = {s: emblem.resize((s, s), Image.LANCZOS) for s in (16, 24, 32)}
    large = {s: full.resize((s, s), Image.LANCZOS) for s in (48, 64, 128, 256)}
    small[32].save(ICONS / "32x32.png")
    frames = [small[16], small[24], small[32], large[48], large[64], large[128], large[256]]
    frames[-1].save(ICONS / "icon.ico", format="ICO", sizes=[f.size for f in frames], append_images=frames[:-1])

    check = Image.open(ICONS / "icon.ico")
    print("icon.ico sizes:", sorted(check.info["sizes"]))


if __name__ == "__main__":
    main()
