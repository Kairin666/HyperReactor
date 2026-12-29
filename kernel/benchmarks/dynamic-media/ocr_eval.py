#!/usr/bin/env python3
"""Read the encoded images with the locally cached EasyOCR model.

This is an OCR recognition probe for visible text/status, not a VLM and not an
end-to-end agent-success measurement.  It makes no network call:
download_enabled=False, and the reader is pointed at the existing
~/.EasyOCR/model cache.  CUDA is required by default; if it is unavailable the
script exits instead of silently falling back to CPU.  Pass --device cpu only
to ask for a CPU run explicitly (the output records which device ran).

For every PPM emitted by bench_dynamic_media (one per successful condition)
it stores the raw OCR boxes, confidence, bounding boxes and reading-order text.
The same reading order is also used by analyze.py to compute token recall.

Reading order: sort boxes by the centre y of their quad, group boxes whose
centre is within max(12 px, 0.45 * box height) of the running line centre,
then sort each line by its left x.  This keeps a line like "Owner: Maya Chen",
which EasyOCR returns as three boxes, contiguous; raw box order is preserved
separately.
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import re
import sys
import time
from pathlib import Path


def normalize(text: str) -> str:
    """Upper-case ASCII letters and digits only, so punctuation/spacing drift cannot fail a field."""
    return re.sub(r"[^A-Z0-9]", "", text.upper())


def annotate(box_quad, text, confidence):
    xs = [float(point[0]) for point in box_quad]
    ys = [float(point[1]) for point in box_quad]
    return {
        "text": str(text),
        "confidence": round(float(confidence), 4),
        "bbox": [[round(float(point[0]), 1), round(float(point[1]), 1)] for point in box_quad],
        "x": round(min(xs), 1),
        "y": round(min(ys), 1),
        "cy": round(sum(ys) / len(ys), 1),
        "h": round(max(ys) - min(ys), 1),
    }


def reading_order(boxes):
    """Group EasyOCR fragments into visual lines, then sort each line by x."""
    lines = []
    for item in sorted(boxes, key=lambda b: (b["cy"], b["x"])):
        tolerance = max(12.0, 0.45 * item["h"])
        if lines and abs(item["cy"] - lines[-1]["cy_ref"]) < tolerance:
            line = lines[-1]
            line["items"].append(item)
            line["cy_ref"] = (line["cy_ref"] * line["n"] + item["cy"]) / (line["n"] + 1)
            line["n"] += 1
        else:
            lines.append({"cy_ref": item["cy"], "n": 1, "items": [item]})
    ordered = []
    for line in lines:
        ordered.extend(sorted(line["items"], key=lambda b: b["x"]))
    return ordered


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--measurements", required=True, help="raw_measurements.json written by bench_dynamic_media")
    parser.add_argument("--images", required=True, help="directory containing the PPM files named in ocr_cases")
    parser.add_argument("--out", required=True, help="raw_ocr.json to write")
    parser.add_argument("--device", choices=["cuda", "cpu"], default="cuda", help="cuda by default; cpu must be explicit")
    parser.add_argument("--only", default=None, help="only cases whose condition_id contains this substring")
    parser.add_argument("--max-cases", type=int, default=None)
    args = parser.parse_args()

    import numpy as np
    import PIL
    import torch

    cuda_available = bool(torch.cuda.is_available())
    if args.device == "cuda" and not cuda_available:
        sys.exit("CUDA was requested but torch.cuda.is_available() is false; refusing a silent CPU fallback (pass --device cpu to run CPU explicitly)")

    import easyocr

    model_dir = Path.home() / ".EasyOCR" / "model"
    cache_files = sorted(
        [{"name": path.name, "bytes": path.stat().st_size} for path in model_dir.glob("*") if path.is_file()],
        key=lambda item: item["name"],
    ) if model_dir.is_dir() else []

    started_reader = time.perf_counter()
    reader = easyocr.Reader(["ch_sim", "en"], gpu=(args.device == "cuda"), download_enabled=False, verbose=False)
    reader_load_s = time.perf_counter() - started_reader

    measurements = json.loads(Path(args.measurements).read_text(encoding="utf-8"))
    cases = measurements.get("ocr_cases", [])
    if not cases:
        sys.exit("measurements has no ocr_cases: rerun bench_dynamic_media with --emit <dir>")
    selected = [case for case in cases if args.only is None or args.only in case["condition_id"]]
    if args.max_cases is not None:
        selected = selected[: args.max_cases]
    print(f"OCR {len(selected)} of {len(cases)} cases on {args.device}; reader load {reader_load_s:.2f}s", flush=True)

    gpu_name = torch.cuda.get_device_name(0) if cuda_available else None
    gpu_memory = int(torch.cuda.get_device_properties(0).total_memory) if cuda_available else None

    results = []
    for index, case in enumerate(selected):
        image_path = os.path.join(args.images, case["file"])
        try:
            from PIL import Image

            with Image.open(image_path) as image:
                array = np.array(image.convert("RGB"))
            # EasyOCR mutates nothing of the array; it accepts HxWx3 RGB uint8.
            started = time.perf_counter()
            raw = reader.readtext(array, detail=1, paragraph=False, text_threshold=0.5, low_text=0.3)
            elapsed = time.perf_counter() - started
            boxes = [annotate(quad, text, confidence) for quad, text, confidence in raw]
            ordered = reading_order(boxes)
            entry = {
                "condition_id": case["condition_id"],
                "file": case["file"],
                "scene": case["scene"],
                "encoding": case["encoding"],
                "frames": case["frames"],
                "tokens": case["tokens"],
                "elapsed_s": round(elapsed, 4),
                "box_count": len(boxes),
                "boxes": boxes,
                "reading_order": [box["text"] for box in ordered],
                "ordered_boxes": [
                    {key: box[key] for key in ("text", "confidence", "x", "y", "cy", "h")} for box in ordered
                ],
                "normalized_text": normalize(" ".join(box["text"] for box in ordered)),
            }
            results.append(entry)
        except Exception as error:  # keep the case and expose the failure; never hide it
            results.append({
                "condition_id": case["condition_id"], "file": case["file"], "scene": case["scene"],
                "encoding": case["encoding"], "frames": case["frames"], "tokens": case["tokens"],
                "error": f"{type(error).__name__}: {error}",
            })
        if (index + 1) % 10 == 0 or index + 1 == len(selected):
            print(f"  [{index + 1}/{len(selected)}] {case['condition_id']} boxes={results[-1].get('box_count', 'ERR')} {results[-1].get('elapsed_s', '')}s", flush=True)

    out = {
        "meta": {
            "tool": "easyocr",
            "easyocr_version": getattr(easyocr, "__version__", "unknown"),
            "torch_version": torch.__version__,
            "torch_cuda_version": torch.version.cuda,
            "device": args.device,
            "cuda_available": cuda_available,
            "gpu_name": gpu_name,
            "gpu_total_memory_bytes": gpu_memory,
            "reader_languages": ["ch_sim", "en"],
            "download_enabled": False,
            "reader_load_s": round(reader_load_s, 4),
            "model_cache": {"directory": "~/.EasyOCR/model", "files": cache_files},
            "readtext_kwargs": {"detail": 1, "paragraph": False, "text_threshold": 0.5, "low_text": 0.3},
            "reading_order": "sort boxes by centre y; group within max(12px, 0.45*box_h); sort each line by left x",
            "normalization": "uppercase ASCII letters and digits only",
            "python": sys.version.split()[0],
            "platform": platform.platform(),
            "pillow": PIL.__version__,
            "numpy": np.__version__,
            "note": "OCR probe of visible text/status; not a VLM and not an end-to-end task-success measurement.",
        },
        "cases": results,
    }
    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(out, ensure_ascii=True, indent=1) + "\n", encoding="utf-8")
    print(f"wrote {len(results)} OCR cases to {out_path}")


if __name__ == "__main__":
    main()
