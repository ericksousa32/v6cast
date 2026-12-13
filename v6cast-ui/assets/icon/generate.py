#!/usr/bin/env python3
"""Writes the v6cast icon: the SVG sources, the PNG sizes and the Windows .ico.

The mark is a V and a slanted I next to it: "VI", six, for v6. It is drawn
in the application's colours: the sidebar's dark grey under a gradient of
the accent blue.

Run it from this directory with `resvg` on the PATH (`cargo install resvg`):

    python3 generate.py

Sizes up to 32 px use a glyph drawn larger, with wider gaps, so that it
still reads as a V and an I on a 16 px title bar. The sidebar badge in
`src/logo.rs` draws the large-size glyph itself; its numbers must stay the
same as GLYPH below.
"""

import math
import pathlib
import struct
import subprocess

# Glyph geometry, in glyph units (y down, top 0, baseline H): the slant of
# the V's left arm, its width, the slant and width of the two slashes, the
# gap between the V's right arm and the I, and the beak at the top left.
GLYPH = dict(H=520, s1=0.10, t=132, s2=0.58, gap=72, beak=100, drop=74, width=0.66, radius=0.225)
SMALL = dict(GLYPH, t=150, gap=120, beak=70, drop=60, width=0.84, radius=0.19)

BG_TOP, BG_BOTTOM, BORDER = "#22252a", "#16171a", "#3a3d44"
GLYPH_FROM, GLYPH_TO = "#3563e9", "#8fb0ff"

# Hicolor sizes for Linux, and the sizes inside the .ico (Windows picks one
# for each display scale: 16 and 32 at 100 %, 20 and 40 at 125 %, ...).
PNG_SIZES = (16, 22, 24, 32, 48, 64, 128, 256, 512)
ICO_SIZES = (16, 20, 24, 32, 40, 48, 64, 256)
SMALL_UP_TO = 32


def polygons(g, size):
    """The three strokes, fitted into a square of `size`."""
    H, s1, t, s2 = g["H"], g["s1"], g["t"], g["s2"]
    # The slashes are as wide as the left arm across their slant.
    t2 = round(t * math.hypot(1, s2) / math.hypot(1, s1))
    left = [(-g["beak"], 0), (t, 0), (t + s1 * H, H), (s1 * H, H), (s1 * g["drop"], g["drop"])]
    b0 = s1 * H + 0.30 * t
    right = [(b0, H), (b0 + t2, H), (b0 + t2 + s2 * H, 0), (b0 + s2 * H, 0)]
    i0 = b0 + t2 + g["gap"]
    slash = [(i0, H), (i0 + t2, H), (i0 + t2 + s2 * H, 0), (i0 + s2 * H, 0)]
    polys = [left, right, slash]
    xs = [x for p in polys for x, _ in p]
    x0, x1 = min(xs), max(xs)
    k = size * g["width"] / (x1 - x0)
    # Optical centre: a touch to the left, as the slashes lean right.
    ox = (size - (x1 - x0) * k) / 2 - x0 * k - size * 0.01
    oy = (size - H * k) / 2
    return [[(round(ox + x * k, 2), round(oy + y * k, 2)) for x, y in p] for p in polys]


def svg(g, size=1024):
    r = size * g["radius"]
    bw = size * 0.008
    strokes = "\n  ".join(
        f'<path d="M{" L".join(f"{x},{y}" for x, y in p)} Z" fill="url(#fg)"/>'
        for p in polygons(g, size)
    )
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 {size} {size}">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="{BG_TOP}"/><stop offset="1" stop-color="{BG_BOTTOM}"/>
    </linearGradient>
    <linearGradient id="fg" gradientUnits="userSpaceOnUse" x1="{size * 0.2}" y1="{size * 0.72}" x2="{size * 0.82}" y2="{size * 0.28}">
      <stop offset="0" stop-color="{GLYPH_FROM}"/><stop offset="1" stop-color="{GLYPH_TO}"/>
    </linearGradient>
  </defs>
  <rect x="{bw / 2}" y="{bw / 2}" width="{size - bw}" height="{size - bw}" rx="{r}" fill="url(#bg)" stroke="{BORDER}" stroke-width="{bw}"/>
  {strokes}
</svg>
"""


def render(source, size, out):
    subprocess.run(["resvg", "-w", str(size), "-h", str(size), source, str(out)], check=True)


def ico(entries, out):
    """A .ico of PNG images (Windows Vista and later read them)."""
    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = len(header) + 16 * len(entries)
    table, data = b"", b""
    for size, png in entries:
        side = 0 if size >= 256 else size
        table += struct.pack("<BBBBHHII", side, side, 0, 0, 1, 32, len(png), offset + len(data))
        data += png
    out.write_bytes(header + table + data)


def main():
    here = pathlib.Path(__file__).resolve().parent
    (here / "v6cast.svg").write_text(svg(GLYPH))
    (here / "v6cast-small.svg").write_text(svg(SMALL))
    source = lambda size: str(here / ("v6cast-small.svg" if size <= SMALL_UP_TO else "v6cast.svg"))

    png_dir = here / "png"
    png_dir.mkdir(exist_ok=True)
    for size in PNG_SIZES:
        render(source(size), size, png_dir / f"v6cast-{size}.png")

    tmp = here / "ico.tmp.png"
    entries = []
    for size in ICO_SIZES:
        render(source(size), size, tmp)
        entries.append((size, tmp.read_bytes()))
    tmp.unlink()
    ico(entries, here / "v6cast.ico")


if __name__ == "__main__":
    main()
