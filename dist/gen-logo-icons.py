#!/usr/bin/env python3
"""Canonical TheKVM logo -> every icon surface.

Source of truth: the ORIGINAL Android adaptive-icon foreground vector
(android-app/app/src/main/res/drawable/ic_launcher_foreground.xml,
restored from git history 32cab95): purple downward arrow #A855F7 over
a teal #2DD4BF horizontal bar, on the near-black #0B0F14 launcher
background. This supersedes the Dec-14 keyboard/mouse derivation
(gen-icons.ps1 / gen-icons2.ps1), which the user rejected.

Renders the vector with cairosvg (exact path data) and derives:
  packaging/windows/assets/logo.png          (1024 master)
  packaging/windows/assets/setup.ico         (256..16 PNG entries)
  packaging/windows/assets/tray-256.png      (256)
  packaging/linux/thekvm.png                 (256)
  android-app mipmap buckets 48/72/96/144/192 (ic_launcher + _round)
Run from repo root:  python dist/gen-logo-icons.py
"""
import io
import pathlib
import struct

import cairosvg
from PIL import Image

ROOT = pathlib.Path(__file__).resolve().parent.parent
BG = "#0B0F14"
ARROW = "#A855F7"
BAR = "#2DD4BF"
ARROW_D = ("M54,28a4,4 0 0 0 -4,4v20.7L38.5,47.4a4,4 0 0 0 -5.1,5.9l16,17.5"
           "a4,4 0 0 0 5.9,0l16,-17.5a4,4 0 0 0 -5.1,-5.9L62,52.7V32A4,4 0 0 0 54,28z")


def render(size: int) -> Image.Image:
    svg = (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 108 108" '
        f'width="{size}" height="{size}">'
        f'<rect width="108" height="108" fill="{BG}"/>'
        f'<path d="{ARROW_D}" fill="{ARROW}"/>'
        f'<rect x="36" y="74" width="36" height="4" fill="{BAR}"/>'
        f'</svg>'
    )
    png = cairosvg.svg2png(bytestring=svg.encode(), output_width=size, output_height=size)
    return Image.open(io.BytesIO(png)).convert("RGB")


def save(img: Image.Image, path: pathlib.Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    img.save(path)
    print("wrote", path.relative_to(ROOT), img.size)


def write_ico(path: pathlib.Path) -> None:
    sizes = [256, 128, 64, 48, 32, 24, 16]
    entries = []
    for s in sizes:
        buf = io.BytesIO()
        render(s).save(buf, "PNG")
        entries.append((s, buf.getvalue()))
    offset = 6 + 16 * len(entries)
    out = io.BytesIO()
    out.write(struct.pack("<HHH", 0, 1, len(entries)))
    for s, data in entries:
        out.write(struct.pack("<BBBBHHII", 0 if s >= 256 else s, 0 if s >= 256 else s,
                              0, 0, 1, 32, len(data), offset))
        offset += len(data)
    for _, data in entries:
        out.write(data)
    path.write_bytes(out.getvalue())
    print("wrote", path.relative_to(ROOT), f"({len(entries)} entries)")


def main() -> None:
    save(render(1024), ROOT / "packaging/windows/assets/logo.png")
    write_ico(ROOT / "packaging/windows/assets/setup.ico")
    save(render(256), ROOT / "packaging/windows/assets/tray-256.png")
    save(render(256), ROOT / "packaging/linux/thekvm.png")
    buckets = {"mipmap-mdpi": 48, "mipmap-hdpi": 72, "mipmap-xhdpi": 96,
               "mipmap-xxhdpi": 144, "mipmap-xxxhdpi": 192}
    res = ROOT / "android-app/app/src/main/res"
    for name, size in buckets.items():
        img = render(size)
        save(img, res / name / "ic_launcher.png")
        save(img, res / name / "ic_launcher_round.png")
    print("all icons derived from the original purple-arrow vector")


if __name__ == "__main__":
    main()
