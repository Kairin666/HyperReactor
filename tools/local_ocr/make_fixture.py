"""Deterministic synthetic UI screenshot used by the local OCR evidence and tests.

No user capture, account, credential or real desktop is involved. Pillow draws a
960x540 panel with five known text lines (four Latin, one Chinese). The same
fixture is written as PNG and as tightly packed RGBA8 for the Rust bridge.
"""
from __future__ import annotations

import argparse
import json
import os

from PIL import Image, ImageDraw, ImageFont

WIDTH, HEIGHT = 960, 540
GROUND_TRUTH = [
    "Account Settings",
    "Display name: Alice Example",
    "Save Changes",
    "Progress 87%",
    "保存更改",
]


def _font(candidates: list[str], size: int):
    for path in candidates:
        try:
            if os.path.exists(path):
                return ImageFont.truetype(path, size)
        except Exception:
            pass
    return ImageFont.load_default()


def render_synthetic_ui() -> Image.Image:
    img = Image.new("RGB", (WIDTH, HEIGHT), (245, 247, 250))
    draw = ImageDraw.Draw(img)
    latin = _font([
        r"C:\Windows\Fonts\segoeui.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ], 44)
    small = _font([
        r"C:\Windows\Fonts\segoeui.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ], 30)
    chinese = _font([
        r"C:\Windows\Fonts\msyh.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
    ], 40)
    draw.rectangle([0, 0, WIDTH, 80], fill=(32, 44, 68))
    draw.text((30, 18), GROUND_TRUTH[0], fill=(255, 255, 255), font=latin)
    draw.rectangle([60, 130, 900, 260], fill=(255, 255, 255), outline=(190, 200, 215), width=2)
    draw.text((90, 165), GROUND_TRUTH[1], fill=(20, 20, 20), font=small)
    draw.text((90, 320), GROUND_TRUTH[2], fill=(10, 90, 200), font=latin)
    draw.text((90, 400), GROUND_TRUTH[4], fill=(20, 20, 20), font=chinese)
    draw.text((520, 320), GROUND_TRUTH[3], fill=(10, 120, 60), font=latin)
    draw.rectangle([520, 400, 880, 420], fill=(220, 225, 232))
    draw.rectangle([520, 400, 820, 420], fill=(20, 160, 90))
    return img


def rgba8_bytes(img: Image.Image) -> bytes:
    return img.convert("RGBA").tobytes()


def write_fixture(out_dir: str) -> dict:
    os.makedirs(out_dir, exist_ok=True)
    img = render_synthetic_ui()
    png = os.path.join(out_dir, "synthetic_ui.png")
    rgba = os.path.join(out_dir, "synthetic_ui.rgba8")
    truth = os.path.join(out_dir, "synthetic_ui.truth.json")
    img.save(png)
    raw = rgba8_bytes(img)
    assert len(raw) == WIDTH * HEIGHT * 4
    with open(rgba, "wb") as fh:
        fh.write(raw)
    with open(truth, "w", encoding="utf-8") as fh:
        json.dump({"width": WIDTH, "height": HEIGHT, "texts": GROUND_TRUTH,
                   "note": "synthetic Pillow drawing; no user capture"}, fh, ensure_ascii=False, indent=2)
    return {"png": png, "rgba8": rgba, "truth": truth, "width": WIDTH, "height": HEIGHT}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="scratch directory for synthetic_ui.*")
    args = ap.parse_args()
    info = write_fixture(args.out)
    print(json.dumps(info, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())