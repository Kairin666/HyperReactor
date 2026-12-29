#!/usr/bin/env python3
"""Deterministic synthetic dynamic-UI corpus for the nine media encodings.

Six 1280x720 screens, sixteen frames each at 16 Hz (62.5 ms apart), rendered with
Pillow from a fixed seed.  Every screen is a synthetic, non-sensitive stand-in
for a dynamic UI family named in the task brief:

  text_change    a document editor: autosave status, typed sentence, revision
  progress       an export dialog: percentage, progress bar, rotating spinner
  pointer        notification settings: pointer travel, hover, two clicks
  scroll         an inbox list that scrolls 12 px per frame under a sticky header
  multi_region   a dashboard whose four independent cards change every frame
  noise          a network monitor with an animated random-noise camera panel

Frames are written as tightly packed RGBA8 (row-major, stride = 4*width) and
described by manifest.json.  The manifest also carries the ground-truth key
tokens for the last frame and, for the pointer screen, the interaction events
that the glyph encoder reads.

Usage:
  python synth_ui.py --out <dir> [--frames 16] [--previews]
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
from functools import lru_cache

from PIL import Image, ImageDraw, ImageFont

W, H = 1280, 720
BASE_US = 10_000_000
CADENCE_US = 62_500
DEFAULT_FRAMES = 16

# ---------------------------------------------------------------- palette ---
BG = (242, 245, 249)
CARD = (255, 255, 255)
BORDER = (214, 221, 231)
INK = (15, 23, 42)
MUTED = (71, 85, 105)
BAR = (28, 39, 61)
ACCENT = (37, 99, 235)
GREEN = (21, 128, 61)
GREEN_BG = (220, 252, 231)
AMBER = (161, 98, 7)
AMBER_BG = (254, 243, 199)
RED = (185, 28, 28)
RED_BG = (254, 226, 226)
BLUE_BG = (219, 234, 254)

FONT_FILES = {
    "regular": [
        r"C:\Windows\Fonts\segoeui.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ],
    "bold": [
        r"C:\Windows\Fonts\segoeuib.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ],
    "mono": [
        r"C:\Windows\Fonts\consola.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ],
}

_resolved: dict[str, str] = {}


@lru_cache(maxsize=256)
def font(kind: str, size: int):
    for path in FONT_FILES[kind]:
        if os.path.exists(path):
            _resolved.setdefault(kind, path)
            return ImageFont.truetype(path, size)
    _resolved.setdefault(kind, "<Pillow default Aileron>")
    return ImageFont.load_default(size=size)


def tw(draw: ImageDraw.ImageDraw, text: str, kind: str, size: int) -> float:
    return draw.textlength(text, font=font(kind, size))


def label(draw, xy, text, size=24, fill=INK, kind="regular", anchor="la"):
    draw.text(xy, text, font=font(kind, size), fill=fill, anchor=anchor)


def shell(active: str, right: str = "Workspace   Docs   Help") -> tuple[Image.Image, ImageDraw.ImageDraw]:
    """Shared app bar; the rest of each screen is drawn by the scene."""
    im = Image.new("RGB", (W, H), BG)
    d = ImageDraw.Draw(im)
    d.rectangle([0, 0, W, 58], fill=BAR)
    d.rounded_rectangle([26, 16, 48, 38], radius=6, fill=ACCENT)
    d.rectangle([32, 21, 42, 33], fill=(255, 255, 255))
    label(d, (60, 29), "ATLAS WORKSPACE", 21, (255, 255, 255), "bold", "lm")
    d.line([(268, 18), (268, 40)], fill=(120, 136, 163), width=1)
    label(d, (288, 29), active, 20, (226, 232, 240), "regular", "lm")
    label(d, (W - 28, 29), right, 18, (203, 213, 225), "regular", "rm")
    return im, d


def card(d, box, radius=14, fill=CARD, outline=BORDER, width=1):
    d.rounded_rectangle(box, radius=radius, fill=fill, outline=outline, width=width)


def pill(d, x, y, h, text, fg, bg, size=22, kind="bold", pad=22):
    w = int(tw(d, text, kind, size)) + pad * 2
    d.rounded_rectangle([x, y, x + w, y + h], radius=h // 2, fill=bg)
    label(d, (x + pad, y + h // 2), text, size, fg, kind, "lm")
    return w


def toast(d, x, y, text, fg=GREEN, bg=GREEN_BG, size=24, pad=22):
    h = 56
    w = int(tw(d, text, "bold", size)) + pad * 2
    d.rounded_rectangle([x, y, x + w, y + h], radius=12, fill=bg, outline=fg, width=2)
    label(d, (x + pad, y + h // 2), text, size, fg, "bold", "lm")
    return w


@lru_cache(maxsize=16)
def cursor_sprite() -> Image.Image:
    """A crisp pointer arrow (tip at 0,0, 26x32) on a transparent tile."""
    tile = Image.new("RGBA", (34, 40), (0, 0, 0, 0))
    d = ImageDraw.Draw(tile)
    pts = [(2, 2), (2, 30), (10, 23), (16, 36), (22, 33), (16, 20), (27, 20)]
    d.polygon([(x + 2, y + 2) for x, y in pts], fill=(0, 0, 0, 90))
    d.polygon(pts, fill=(255, 255, 255, 255), outline=(15, 23, 42, 255))
    d.line(pts + [pts[0]], fill=(15, 23, 42, 255), width=2)
    return tile


def draw_cursor(im: Image.Image, x: int, y: int) -> None:
    tile = cursor_sprite()
    # Paste with an alpha mask so the arrow stays crisp over any card.
    im.paste(tile, (int(x) - 2, int(y) - 2), tile)


# =============================================================== 1 text ====
TEXT_FINAL_SENTENCE = "Final review is complete."
TEXT_STATUSES = [
    (range(0, 4), "STATUS: IDLE", MUTED, (226, 232, 240)),
    (range(4, 8), "STATUS: EDITING", AMBER, AMBER_BG),
    (range(8, 12), "STATUS: SAVING", ACCENT, BLUE_BG),
    (range(12, 99), "STATUS: SAVED", GREEN, GREEN_BG),
]


def scene_text_change(i: int, n: int) -> Image.Image:
    im, d = shell("Documents  /  Design review")
    card(d, [96, 94, 1184, 662], radius=16)
    label(d, (136, 126), "Design review notes", 36, INK, "bold")
    for rng, text, fg, bg in TEXT_STATUSES:
        if i in rng:
            st = text
            w = int(tw(d, st, "bold", 24)) + 44
            pill(d, 1144 - w, 126, 48, st, fg, bg, 24, "bold", 22)
            break
    d.line([(136, 196), (1144, 196)], fill=BORDER, width=1)
    label(d, (136, 222), "Owner: Maya Chen", 30, INK)
    label(d, (136, 278), "Due: Friday, 14:00", 30, INK)
    rev = 5 + (i >= 5) + (i >= 10)
    label(d, (136, 334), f"Revision {rev} approved", 30, INK)
    # The sentence is typed over the first 13 frames.
    typed = TEXT_FINAL_SENTENCE[: min(len(TEXT_FINAL_SENTENCE), max(0, i * 2 + 3))]
    label(d, (136, 404), typed, 34, INK, "bold")
    if i < 13:
        caret_x = 136 + int(tw(d, typed, "bold", 34)) + 3
        d.rectangle([caret_x, 404, caret_x + 2, 442], fill=ACCENT)
    # A small checklist that ticks over as the revision is approved.
    for k in range(3):
        y = 486 + k * 44
        done = i >= 3 + k * 4
        d.rounded_rectangle([138, y, 162, y + 24], radius=6, fill=GREEN if done else (226, 232, 240))
        if done:
            d.line([(144, y + 12), (149, y + 18), (157, y + 8)], fill=(255, 255, 255), width=3)
        label(d, (180, y + 12), ["Draft checked", "Review signed off", "Shared with team"][k], 23, INK, "regular", "lm")
    if i >= 13:
        toast(d, 770, 572, "Draft saved", GREEN, GREEN_BG, 24)
    # Footer hint on the card.
    label(d, (136, 628), "Autosave on  -  Last edit just now", 19, MUTED)
    return im


TEXT_TOKENS = [
    "Design review notes",
    "STATUS: SAVED",
    "Owner: Maya Chen",
    "Due: Friday 14:00",
    "Revision 7 approved",
    "Final review is complete",
    "Draft saved",
]


# ============================================================ 2 progress ===
def scene_progress(i: int, n: int) -> Image.Image:
    im, d = shell("Export center")
    card(d, [150, 96, 1130, 650], radius=16)
    pct = [12, 15, 19, 24, 29, 35, 42, 49, 56, 64, 72, 79, 86, 91, 96, 100][min(i, 15)]
    done = pct == 100
    # Left circular progress ring.
    cx, cy, rad = 284, 300, 74
    d.ellipse([cx - rad, cy - rad, cx + rad, cy + rad], outline=(226, 232, 240), width=16)
    d.arc([cx - rad, cy - rad, cx + rad, cy + rad], start=-90, end=-90 + int(360 * pct / 100),
          fill=GREEN if done else ACCENT, width=16)
    if done:
        d.line([(cx - 28, cy + 2), (cx - 8, cy + 22), (cx + 32, cy - 20)], fill=GREEN, width=10)
    else:
        # rotating three-dot spinner inside the ring
        import math
        for k in range(3):
            a = (i * 0.5 + k * 2.094) % (2 * 3.14159)
            px = cx + int(math.cos(a) * 24)
            py = cy + int(math.sin(a) * 24)
            d.ellipse([px - 6, py - 6, px + 6, py + 6], fill=ACCENT)
    heading = "EXPORT COMPLETE" if done else "Exporting project archive"
    label(d, (404, 156), heading, 40, GREEN if done else INK, "bold")
    sub = "All 128 files uploaded" if done else f"Uploading file {min(128, 8 + pct * 128 // 100)} of 128"
    label(d, (404, 222), sub, 28, INK)
    label(d, (404, 282), f"PROGRESS {pct}%", 52, GREEN if done else INK, "bold")
    # Progress bar.
    x0, x1, y0, y1 = 404, 1084, 376, 412
    d.rounded_rectangle([x0, y0, x1, y1], radius=18, fill=(226, 232, 240))
    fill_w = max(18, int((x1 - x0) * pct / 100))
    d.rounded_rectangle([x0, y0, x0 + fill_w, y1], radius=18, fill=GREEN if done else ACCENT)
    label(d, (404, 442), "ZIP archive  -  248 MB  -  Cloud backup", 22, MUTED)
    d.line([(404, 492), (1084, 492)], fill=BORDER, width=1)
    label(d, (404, 518), "Destination", 22, MUTED)
    label(d, (404, 556), "Team Drive / Releases / 2026-12", 28, INK, "bold")
    # Percent pill on the right of the bar.
    pill(d, 1030, 296, 48, f"{pct}%", GREEN if done else ACCENT, GREEN_BG if done else BLUE_BG, 26, "bold", 22)
    return im


PROGRESS_TOKENS = ["EXPORT COMPLETE", "All 128 files uploaded", "PROGRESS 100%", "ZIP archive 248 MB"]


# ============================================================= 3 pointer ===
POINTER_PATH = [
    (290, 630), (330, 620), (380, 590), (430, 540),
    (500, 480), (590, 430), (690, 380), (790, 340),
    (880, 314), (960, 318), (960, 318), (960, 318),
    (1010, 464), (1050, 548), (1102, 612), (1102, 612),
]
CLICK_FRAMES = {11: (960, 318), 14: (1102, 612)}
POINTER_HOVER_FRAMES = range(8, 12)
POINTER_ON_FROM = 11


def scene_pointer(i: int, n: int) -> Image.Image:
    im, d = shell("Settings  /  Notifications")
    card(d, [96, 92, 1184, 662], radius=16)
    label(d, (136, 126), "Notification settings", 36, INK, "bold")
    label(d, (136, 178), "Choose how Atlas keeps you posted.", 23, MUTED)
    d.line([(136, 222), (1144, 222)], fill=BORDER, width=1)

    rows = [
        ("Email alerts", i >= POINTER_ON_FROM),
        ("Desktop alerts", True),
        ("Weekly digest", False),
    ]
    for k, (name, on) in enumerate(rows):
        y = 248 + k * 92
        hovered = k == 0 and i in POINTER_HOVER_FRAMES
        if hovered:
            d.rounded_rectangle([124, y - 10, 1156, y + 62], radius=12, fill=BLUE_BG)
        label(d, (156, y + 26), f"{name}:", 30, INK, "bold" if hovered else "regular", "lm")
        state = "ON" if on else "OFF"
        value_x = 156 + int(tw(d, f"{name}:", "regular", 30)) + 18
        label(d, (value_x, y + 26), state, 30, GREEN if on else MUTED, "bold", "lm")
        # Toggle switch on the far right.
        tx0, ty0, tx1, ty1 = 1000, y + 4, 1100, y + 48
        d.rounded_rectangle([tx0, ty0, tx1, ty1], radius=22, fill=GREEN if on else (203, 213, 225))
        knob_x = tx1 - 24 if on else tx0 + 24
        d.ellipse([knob_x - 18, y + 8, knob_x + 18, y + 44], fill=(255, 255, 255))
        d.line([(136, y + 66), (1144, y + 66)], fill=BORDER, width=1)
    # A nicety row so the card fills the screen.
    label(d, (156, 534), "Quiet hours: 22:00 - 07:00", 26, INK)
    label(d, (156, 580), "Sound: Chime", 26, MUTED)
    # Apply button.
    bx0, by0, bx1, by1 = 884, 556, 1120, 622
    d.rounded_rectangle([bx0, by0, bx1, by1], radius=12, fill=ACCENT if i >= 12 else (147, 180, 242))
    label(d, (bx0 + 18, (by0 + by1) // 2), "Apply changes", 27, (255, 255, 255), "bold", "lm")
    if i >= 14:
        toast(d, 540, 566, "Settings applied", GREEN, GREEN_BG, 26)
    px, py = POINTER_PATH[min(i, len(POINTER_PATH) - 1)]
    # Click ripple rings on the two clicked frames (stay visible briefly).
    if i == 11 or i == 12:
        d.ellipse([px - 26, py - 26, px + 26, py + 26], outline=ACCENT, width=4)
    if i == 14 or i == 15:
        d.ellipse([px - 18, py - 18, px + 18, py + 18], outline=ACCENT, width=4)
    draw_cursor(im, px, py)
    return im


POINTER_TOKENS = [
    "Notification settings",
    "Email alerts: ON",
    "Desktop alerts: ON",
    "Weekly digest: OFF",
    "Settings applied",
]


def pointer_events(n: int) -> list[dict]:
    """Events in the last 1 s wind up in the glyph encoder's window."""
    events = []
    final_us = BASE_US + (n - 1) * CADENCE_US
    for i in range(0, n):
        at = BASE_US + i * CADENCE_US
        x, y = POINTER_PATH[i]
        # The glyph encoder keeps events in the 1 s before the final frame.
        if at >= final_us - 1_000_000:
            events.append({"kind": "move", "at_us": at, "x": x, "y": y, "text": None, "until_us": None})
    for i, (x, y) in CLICK_FRAMES.items():
        if i < n:
            events.append({"kind": "click", "at_us": BASE_US + i * CADENCE_US, "x": x, "y": y, "text": None, "until_us": None})
    for i in (10,):
        if i < n:
            events.append({"kind": "hover", "at_us": BASE_US + i * CADENCE_US, "x": 960, "y": 318, "text": None, "until_us": None})
    events.append({"kind": "key", "at_us": BASE_US + (n - 2) * CADENCE_US, "x": 1040, "y": 580, "text": "Enter", "until_us": None})
    events.sort(key=lambda e: e["at_us"])
    return events


# ============================================================== 4 scroll ====
ROW_H = 88
SUBJECTS = [
    ("Security audit passed", "From: Priya Nair  -  Today 09:12"),
    ("Quarterly roadmap", "From: Tom Okafor  -  Today 08:47"),
    ("Design review notes", "From: Maya Chen  -  Today 08:21"),
    ("Budget forecast", "From: Finance  -  Today 07:58"),
    ("New team members", "From: People Ops  -  Yesterday"),
    ("Release 3.2 status", "From: Build bot  -  Yesterday"),
    ("Customer feedback", "From: Support  -  Yesterday"),
    ("Weekly digest", "From: Atlas Weekly  -  Mon"),
    ("Invoice received", "From: Billing  -  Mon"),
    ("Office relocation", "From: Facilities  -  Fri"),
    ("Training schedule", "From: Academy  -  Thu"),
    ("IT maintenance", "From: IT Desk  -  Wed"),
]
SCROLL_STEP = 12
SCROLL_VIEW = (150, 168, 1130, 628)


def scene_scroll(i: int, n: int) -> Image.Image:
    im, d = shell("Mail  /  Inbox")
    label(d, (150, 102), "INBOX - 24 messages", 38, INK, "bold")
    pill(d, 1016, 100, 48, "3 new", GREEN, GREEN_BG, 24, "bold", 22)
    card(d, [150, 168, 1130, 628], radius=14)
    # Scrollable rows are rendered on a clipped layer.
    vx0, vy0, vx1, vy1 = SCROLL_VIEW
    vw, vh = vx1 - vx0, vy1 - vy0
    layer = Image.new("RGB", (vw, vh), CARD)
    ld = ImageDraw.Draw(layer)
    offset = i * SCROLL_STEP
    for k, (subject, preview) in enumerate(SUBJECTS):
        y = k * ROW_H - offset
        if y > vh or y + ROW_H < 0:
            continue
        # avatar bubble with initials
        ld.ellipse([26, y + 20, 74, y + 68], fill=(219, 234, 254) if k % 2 else (224, 231, 255))
        label(ld, (50, y + 44), subject[:1], 26, ACCENT, "bold", "mm")
        label(ld, (96, y + 22), subject, 30, INK, "bold")
        label(ld, (96, y + 60), preview, 20, MUTED)
        ld.line([(24, y + ROW_H - 1), (vw - 30, y + ROW_H - 1)], fill=BORDER, width=1)
    im.paste(layer, (vx0, vy0))
    # Scrollbar on the right edge of the card.
    track_x = vx1 - 14
    d.rounded_rectangle([track_x, vy0 + 12, track_x + 6, vy1 - 12], radius=3, fill=(226, 232, 240))
    thumb_h = 150
    travel = (vy1 - vy0 - 24) - thumb_h
    ty = vy0 + 12 + int(travel * i / max(1, n - 1))
    d.rounded_rectangle([track_x, ty, track_x + 6, ty + thumb_h], radius=3, fill=ACCENT)
    label(d, (150, 664), "Scrolled to messages 4 - 8  -  Updated just now", 21, MUTED)
    return im


SCROLL_TOKENS = [
    "INBOX 24 messages",
    "Design review notes",
    "Budget forecast",
    "New team members",
    "Release 3.2 status",
    "Customer feedback",
]


# ========================================================= 5 multi_region ===
def _values(seq, i):
    return seq[min(i, len(seq) - 1)]


CPU = [38, 42, 45, 49, 53, 45, 51, 58, 63, 60, 57, 62, 66, 69, 64, 64]
MEM = [46, 47, 47, 48, 49, 50, 49, 47, 46, 48, 49, 50, 51, 50, 48, 48]
BUILD = [40, 44, 47, 51, 55, 59, 63, 67, 70, 74, 77, 80, 82, 84, 86, 87]
ALERTS = [3, 3, 4, 4, 4, 5, 5, 5, 7, 7, 8, 8, 9, 9, 12, 12]


def scene_multi_region(i: int, n: int) -> Image.Image:
    im, d = shell("System dashboard", "Live   Export   Help")
    label(d, (64, 92), "SYSTEM DASHBOARD", 38, INK, "bold")
    d.ellipse([1084, 100, 1100, 116], fill=GREEN)
    label(d, (1110, 108), "LIVE", 22, GREEN, "bold", "lm")
    cards = [
        (64, 148, 628, 396, "CPU LOAD", f"{_values(CPU, i)}%", ACCENT, ACCENT),
        (652, 148, 1216, 396, "MEMORY", f"{_values(MEM, i)}%", (109, 40, 217), (124, 58, 237)),
        (64, 420, 628, 668, "BUILD PROGRESS", f"{_values(BUILD, i)}%", GREEN, GREEN),
        (652, 420, 1216, 668, "ALERTS", f"{_values(ALERTS, i)}", RED, RED),
    ]
    for cx0, cy0, cx1, cy1, name, value, fg, barcol in cards:
        card(d, [cx0, cy0, cx1, cy1], radius=16)
        d.rounded_rectangle([cx0 + 30, cy0 + 28, cx0 + 38, cy0 + 108], radius=4, fill=barcol)
        label(d, (cx0 + 58, cy0 + 44), f"{name} {value}", 44, INK, "bold")
        label(d, (cx0 + 58, cy0 + 108), "Last 16 samples  -  updated now", 20, MUTED)
        # Sparkline-ish bars: last 16 readings scaled to the card width.
        series = {"CPU": CPU, "MEM": MEM, "BUILD": BUILD, "ALERT": ALERTS}.get(name.split()[0][:5], None)
        if name.startswith("CPU"):
            series = CPU
        elif name.startswith("MEMORY"):
            series = MEM
        elif name.startswith("BUILD"):
            series = BUILD
        else:
            series = ALERTS
        lo, hi = min(series), max(series)
        bars = 20
        bx0, bx1 = cx0 + 30, cx1 - 30
        gap = 6
        bw = (bx1 - bx0 - gap * (bars - 1)) // bars
        for k in range(bars):
            idx = (i - bars + 1 + k) % len(series)
            val = series[idx]
            frac = (val - lo) / max(1, hi - lo)
            bh = 12 + int(frac * 70)
            x = bx0 + k * (bw + gap)
            base = cy1 - 28
            color = barcol if k < bars - 1 else (15, 23, 42)
            d.rounded_rectangle([x, base - bh, x + bw, base], radius=3, fill=color)
    return im


MULTI_TOKENS = ["SYSTEM DASHBOARD", "CPU LOAD 64%", "MEMORY 48%", "BUILD PROGRESS 87%", "ALERTS 12"]


# =============================================================== 6 noise ====
LOSS = [1, 1, 2, 2, 3, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 12]


def scene_noise(i: int, n: int) -> Image.Image:
    im, d = shell("Network monitor", "Status   Logs   Help")
    label(d, (70, 86), "NETWORK MONITOR", 38, INK, "bold")
    # Left: clean readable telemetry card.
    card(d, [70, 142, 628, 650], radius=16)
    label(d, (104, 176), "SIGNAL STATUS", 30, MUTED, "bold")
    if i >= 11:
        state, fg, bg = "SIGNAL UNSTABLE", RED, RED_BG
    elif i >= 5:
        state, fg, bg = "SIGNAL DEGRADED", AMBER, AMBER_BG
    else:
        state, fg, bg = "SIGNAL OK", GREEN, GREEN_BG
    pill(d, 104, 222, 58, state, fg, bg, 28, "bold", 22)
    loss = LOSS[min(i, len(LOSS) - 1)]
    label(d, (104, 318), f"PACKET LOSS {loss}%", 46, INK, "bold")
    label(d, (104, 392), "QUALITY SCORE " + str(max(38, 99 - loss * 4)) + " / 100", 28, INK)
    # A tiny latency chart whose line drops as the loss rises.
    d.rounded_rectangle([104, 458, 594, 598], radius=10, fill=(248, 250, 252), outline=BORDER)
    pts = []
    rng = random.Random(7000 + i)
    for k in range(24):
        pts.append((112 + k * 20, 560 - int(loss * 3 + k * 0.7 + rng.randint(-8, 8))))
    d.line(pts, fill=RED if i >= 11 else ACCENT, width=4, joint="curve")
    label(d, (104, 614), "Probe: edge-gateway-03", 21, MUTED)
    # Right: an animated camera noise mosaic in a dark panel.
    px0, py0, px1, py1 = 652, 142, 1210, 650
    d.rounded_rectangle([px0, py0, px1, py1], radius=16, fill=(8, 15, 28))
    pw, ph = 32, 30
    rng = random.Random(9000 + i * 17)
    tile = px1 - px0 - 8
    cell = tile // pw
    for gy in range(ph):
        for gx in range(pw):
            v = rng.randrange(20, 235)
            tint = rng.choice((0, 5, 10, -5))
            col = (max(0, min(255, v + tint)), max(0, min(255, v)), max(0, min(255, v - tint)))
            x = px0 + 4 + gx * cell
            y = py0 + 4 + gy * cell
            d.rectangle([x, y, x + cell, y + cell], fill=col)
    # A translucent-looking status strip (drawn opaque) over the noise.
    d.rectangle([px0 + 4, py0 + 4, px0 + 4 + 260, py0 + 52], fill=(8, 15, 28))
    label(d, (px0 + 18, py0 + 16), "CAM 03  -  NOISE FEED", 22, (226, 232, 240), "bold")
    # Scanning highlight bar driven by the frame index.
    scan_y = py0 + 60 + (i * 33) % (ph - 4)
    d.rectangle([px0 + 4, scan_y, px1 - 4, scan_y + 3], fill=(125, 211, 252))
    return im


NOISE_TOKENS = ["NETWORK MONITOR", "SIGNAL STATUS", "SIGNAL UNSTABLE", "PACKET LOSS 12%", "Probe: edge-gateway-03"]


SCENES = [
    {
        "name": "text_change", "family": "文字变化", "draw": scene_text_change, "tokens": TEXT_TOKENS,
        "description": "Document editor: autosave status cycles IDLE>EDITING>SAVING>SAVED, a sentence is typed, the revision ticks up and a Draft saved toast appears on the last frames.",
    },
    {
        "name": "progress", "family": "进度", "draw": scene_progress, "tokens": PROGRESS_TOKENS,
        "description": "Export dialog: percent climbs 12..100, progress bar and rotating spinner animate; last frame is EXPORT COMPLETE.",
    },
    {
        "name": "pointer", "family": "移动指针", "draw": scene_pointer, "tokens": POINTER_TOKENS, "events": pointer_events,
        "description": "Notification settings: pointer travels, hovers and clicks Email alerts ON at frame 11, clicks Apply at frame 14; Settings applied toast on the last frame. Move/click/hover/key events accompany it for glyph.",
    },
    {
        "name": "scroll", "family": "滚动", "draw": scene_scroll, "tokens": SCROLL_TOKENS,
        "description": "Inbox list: 12 px per frame scroll under a sticky header, scrollbar thumb travels; rows 4-8 are fully visible on the last frame.",
    },
    {
        "name": "multi_region", "family": "多区域", "draw": scene_multi_region, "tokens": MULTI_TOKENS,
        "description": "Four dashboard cards (CPU, memory, build, alerts) each change value and sparkline bars every frame.",
    },
    {
        "name": "noise", "family": "噪声", "draw": scene_noise, "tokens": NOISE_TOKENS,
        "description": "Network monitor: clean telemetry card on the left changes status/loss, while a camera panel on the right shows fresh random noise and a scanning bar every frame.",
    },
]


def rgba_bytes(im: Image.Image) -> bytes:
    return im.convert("RGBA").tobytes()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", required=True, help="directory for frames/ and manifest.json")
    parser.add_argument("--frames", type=int, default=DEFAULT_FRAMES)
    parser.add_argument("--previews", action="store_true", help="also write PNG previews of the last frame")
    args = parser.parse_args()
    if args.frames < 4 or args.frames > 32:
        parser.error("--frames must be in 4..32")
    out = os.path.abspath(args.out)
    frames_dir = os.path.join(out, "frames")
    os.makedirs(frames_dir, exist_ok=True)
    manifest = {
        "width": W, "height": H, "base_us": BASE_US, "cadence_us": CADENCE_US,
        "frames": args.frames, "font_files": {},
        "scenes": [],
    }
    for scene in SCENES:
        name = scene["name"]
        sdir = os.path.join(frames_dir, name)
        os.makedirs(sdir, exist_ok=True)
        rel_frames = []
        for i in range(args.frames):
            im = scene["draw"](i, args.frames)
            path = os.path.join(sdir, f"{i:02d}.rgba")
            with open(path, "wb") as handle:
                handle.write(rgba_bytes(im))
            rel_frames.append(os.path.join("frames", name, f"{i:02d}.rgba").replace("\\", "/"))
            if args.previews and i in (args.frames - 1, args.frames // 2):
                im.save(os.path.join(out, f"{name}_{i:02d}.png"))
        entry = {
            "name": name, "family": scene["family"], "description": scene["description"],
            "frames": rel_frames,
            "captured_us": [BASE_US + i * CADENCE_US for i in range(args.frames)],
            "ground_truth": {"tokens": scene["tokens"]},
            "events": scene["events"](args.frames) if "events" in scene else [],
        }
        manifest["scenes"].append(entry)
    # font() resolves lazily while drawing, so record the actual fonts after all scenes rendered.
    manifest["font_files"] = dict(_resolved)
    font_sha256 = {}
    for kind, path in manifest["font_files"].items():
        if os.path.isfile(path):
            digest = hashlib.sha256()
            with open(path, "rb") as font_handle:
                for chunk in iter(lambda: font_handle.read(1 << 20), b""):
                    digest.update(chunk)
            font_sha256[kind] = digest.hexdigest()
        else:
            font_sha256[kind] = None
    manifest["font_sha256"] = font_sha256
    with open(os.path.join(out, "manifest.json"), "w", encoding="utf-8", newline="\n") as handle:
        json.dump(manifest, handle, ensure_ascii=True, indent=1)
        handle.write("\n")
    print(f"wrote {len(SCENES)} scenes x {args.frames} frames to {out}")
    print("fonts:", json.dumps(_resolved))


if __name__ == "__main__":
    main()
