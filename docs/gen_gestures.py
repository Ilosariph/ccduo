#!/usr/bin/env python3
"""Render docs/gestures.gif: the default two-mouse gestures (merged profile).

nix-shell -p "python3.withPackages(p:[p.pillow])" --run "python3 docs/gen_gestures.py"
"""

import math
import subprocess
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

SS = 2  # supersampling
CELL_W, CELL_H = 230, 196
COLS = 4
FRAMES = 30
FRAME_MS = 48

BG = (24, 26, 33)
CARD = (34, 37, 46)
TEXT = (232, 234, 240)
MUTED = (140, 146, 160)
SEC = (190, 140, 255)  # 2nd mouse
PRI = (110, 180, 255)  # 1st mouse

DIRS = {"north": (0, -1), "south": (0, 1), "east": (1, 0), "west": (-1, 0)}
ARROW = {"north": "↑", "south": "↓", "east": "→", "west": "←"}

# (row "<secondary>-<primary>", label) — defaults of profiles.merged, grouped by shape.
GESTURES = [
    ("north-north", "scroll up"),
    ("south-south", "scroll down"),
    ("west-west", "scroll left"),
    ("east-east", "scroll right"),
    ("west-east", "zoom in"),
    ("east-west", "zoom out"),
    ("north-south", "split / merge"),
    ("south-north", "change app"),
    ("east-north", "volume up"),
    ("east-south", "volume down"),
    ("north-east", "next tab"),
    ("north-west", "prev tab"),
    ("west-north", "change app"),
    ("west-south", "show desktop*"),
    ("south-east", "warp 1st"),
    ("south-west", "warp 2nd"),
]


def font(style: str, size: int) -> ImageFont.FreeTypeFont:
    path = subprocess.run(
        ["fc-match", "-f", "%{file}", f"DejaVu Sans:style={style}"],
        capture_output=True,
        text=True,
    ).stdout
    return ImageFont.truetype(path, size * SS)


F_LABEL = font("Bold", 17)
F_ROW = font("Book", 12)
F_TAG = font("Bold", 10)
F_TITLE = font("Bold", 20)
F_FOOT = font("Book", 12)


def ease(t: float) -> float:
    """0→1→0 stroke: quick out, hold, return."""
    if t < 0.45:
        x = t / 0.45
        return 1 - (1 - x) ** 3
    if t < 0.65:
        return 1.0
    x = (t - 0.65) / 0.35
    return 1 - x * x * (3 - 2 * x)


def mouse(d: ImageDraw.ImageDraw, cx: float, cy: float, color, tag: str):
    w, h = 34 * SS, 50 * SS
    x0, y0 = cx - w / 2, cy - h / 2
    d.rounded_rectangle((x0, y0, x0 + w, y0 + h), radius=16 * SS, fill=CARD, outline=color, width=3 * SS)
    d.line((cx, y0 + 2 * SS, cx, y0 + h * 0.4), fill=color, width=2 * SS)
    d.line((x0 + 2 * SS, y0 + h * 0.4, x0 + w - 2 * SS, y0 + h * 0.4), fill=color, width=2 * SS)
    d.text((cx, y0 + h * 0.7), tag, font=F_TAG, fill=color, anchor="mm")


def arrow(d: ImageDraw.ImageDraw, x0, y0, x1, y1, color, alpha: float):
    if alpha <= 0.02:
        return
    c = tuple(int(BG[i] + (color[i] - BG[i]) * alpha) for i in range(3))
    d.line((x0, y0, x1, y1), fill=c, width=4 * SS)
    ang = math.atan2(y1 - y0, x1 - x0)
    s = 10 * SS
    pts = [
        (x1 + math.cos(ang) * s * 0.6, y1 + math.sin(ang) * s * 0.6),
        (x1 + math.cos(ang + 2.5) * s, y1 + math.sin(ang + 2.5) * s),
        (x1 + math.cos(ang - 2.5) * s, y1 + math.sin(ang - 2.5) * s),
    ]
    d.polygon(pts, fill=c)


def cell(d: ImageDraw.ImageDraw, ox: float, oy: float, row: str, label: str, t: float):
    sec, pri = row.split("-")
    d.rounded_rectangle(
        (ox + 6 * SS, oy + 6 * SS, ox + (CELL_W - 6) * SS, oy + (CELL_H - 6) * SS),
        radius=12 * SS,
        fill=(30, 33, 41),
    )
    reach = 14 * SS
    k = ease(t)
    cy = oy + 80 * SS
    for name, base_x, color, tag in (
        (sec, ox + 62 * SS, SEC, "2nd"),
        (pri, ox + (CELL_W - 62) * SS, PRI, "1st"),
    ):
        dx, dy = DIRS[name]
        mx, my = base_x + dx * reach * k, cy + dy * reach * k
        mouse(d, mx, my, color, tag)
        # Direction arrow just ahead of the mouse.
        gap = (21 if dx else 29) * SS
        a0 = (mx + dx * gap, my + dy * gap)
        arrow(d, *a0, a0[0] + dx * 12 * SS, a0[1] + dy * 12 * SS, color, 0.45 + 0.55 * k)
    d.text((ox + CELL_W / 2 * SS, oy + 158 * SS), label, font=F_LABEL, fill=TEXT, anchor="mm")
    d.text(
        (ox + CELL_W / 2 * SS, oy + 178 * SS),
        f"{row}  {ARROW[sec]}{ARROW[pri]}",
        font=F_ROW,
        fill=MUTED,
        anchor="mm",
    )


def main(out: Path):
    rows = math.ceil(len(GESTURES) / COLS)
    head, foot = 44, 30
    W, H = CELL_W * COLS, CELL_H * rows + head + foot
    frames = []
    for f in range(FRAMES):
        img = Image.new("RGB", (W * SS, H * SS), BG)
        d = ImageDraw.Draw(img)
        d.text((16 * SS, 22 * SS), "ccduo default gestures (merged)", font=F_TITLE, fill=TEXT, anchor="lm")
        d.text(((W - 100) * SS, 22 * SS), "2nd mouse", font=F_ROW, fill=SEC, anchor="rm")
        d.text(((W - 16) * SS, 22 * SS), "1st mouse", font=F_ROW, fill=PRI, anchor="rm")
        for i, (row, label) in enumerate(GESTURES):
            # Stagger cells slightly so the grid ripples.
            t = ((f / FRAMES) - (i % COLS) * 0.03 - (i // COLS) * 0.03) % 1.0
            cell(d, (i % COLS) * CELL_W * SS, (head + (i // COLS) * CELL_H) * SS, row, label, t)
        d.text(
            (16 * SS, (H - foot / 2) * SS),
            "Move both mice at once. Row = <2nd direction>-<1st direction>.  * unset by default on Linux",
            font=F_FOOT,
            fill=MUTED,
            anchor="lm",
        )
        frames.append(img.resize((W, H), Image.LANCZOS).quantize(colors=32, dither=Image.Dither.NONE))
    frames[0].save(out, save_all=True, append_images=frames[1:], duration=FRAME_MS, loop=0, optimize=True)
    print(f"wrote {out} ({out.stat().st_size // 1024} KiB)")


if __name__ == "__main__":
    main(Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).with_name("gestures.gif"))
