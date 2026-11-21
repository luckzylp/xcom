#!/usr/bin/env python3
"""Compose the Windows icon from the PNGs `make-icons.py` generates.

Run from the repository root:

    python3 packaging/make-ico.py

Writes `packaging/icons/xcom.ico`.  Unlike `make-icons.py`, which redraws the
badge for each size and therefore needs a monospace font, this only resamples
the committed PNGs, so it runs anywhere Pillow is available.

The sizes are the ones Windows asks for: the title bar hint icons (16/24), the
taskbar, Alt-Tab and small shell views (32/48/64), and the large tiles (128/256).
"""

from pathlib import Path

from PIL import Image

ICONS = Path(__file__).resolve().parent / "icons"
SIZES = (16, 24, 32, 48, 64, 128, 256)
# The largest drawing; Pillow resamples it down to every requested size.
MASTER = ICONS / "xcom-512.png"


def main() -> None:
    image = Image.open(MASTER).convert("RGBA")
    out = ICONS / "xcom.ico"
    image.save(out, format="ICO", sizes=[(size, size) for size in SIZES])
    print(f"wrote {out.relative_to(ICONS.parent.parent)}")


if __name__ == "__main__":
    main()
