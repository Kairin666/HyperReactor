#!/usr/bin/env python3
"""Aggregate the raw dynamic-media measurements and EasyOCR results.

Inputs are the unmodified JSON files written by bench_dynamic_media and
ocr_eval.py.  Outputs:

  summary_conditions.csv   one row per (scene, encoding, frame count): payload,
                           P50/P95/max latency and frame-age stats over repeats,
                           strict/fuzzy OCR token recall or the rejection reason
  summary_pooled.csv       per encoding x frame count, pooled over six scenes
                           and all repeats (clearly a mixed-scene distribution)
  summary_tokens_n8.csv    token hit/miss detail for the 54 N=8 conditions
  report_tables.md         the numeric tables used in the checkpoint report
  figures (optional)       payload, latency/components, OCR recall heatmap and
                           curves, plus a 3x3 contact sheet decoded from PPMs

P50/P95 are linear-interpolated percentiles over the measured repetitions.
Frame ages are capture-to-request-ready ages: newest_age_us = total time from
the last capture to the serialised input_image part, oldest/mean add the
window span offsets.  No queue, network or model time is included.
"""
from __future__ import annotations

import argparse
import csv
import json
import math
import re
from decimal import Decimal, ROUND_HALF_UP
from pathlib import Path

ENCODINGS = ["raw", "flow", "rgb", "rank", "slit", "boxes", "glyph", "trail", "grid"]
SCENES = ["text_change", "progress", "pointer", "scroll", "multi_region", "noise"]
STAGE_FIELDS = ["encode_ns", "jpeg_ns", "base64_data_url_ns", "json_ns", "total_ns"]
AGE_FIELDS = ["newest_age_us", "oldest_age_us", "mean_age_us"]


def norm(text: str) -> str:
    return re.sub(r"[^A-Z0-9]", "", text.upper())


def percentile(values, q):
    if not values:
        return None
    ordered = sorted(values)
    k = (len(ordered) - 1) * q / 100.0
    lo = int(math.floor(k))
    hi = min(lo + 1, len(ordered) - 1)
    return ordered[lo] + (ordered[hi] - ordered[lo]) * (k - lo)


def stats_ms(ns_values):
    ms = [value / 1e6 for value in ns_values]
    return percentile(ms, 50), percentile(ms, 95), max(ms), sum(ms) / len(ms)


def rounded_ratio(total: int, count: int, divisor: int, digits: int) -> str:
    """Exact integer ratio -> decimal string, rounded half up (the one rule for all means)."""
    value = Decimal(total) / Decimal(count) / Decimal(divisor)
    return str(value.quantize(Decimal(1).scaleb(-digits), rounding=ROUND_HALF_UP))


def mean_ms_text(ns_values, digits: int = 3) -> str:
    """Timing mean from the exact integer-nanosecond sum, rounded half up to 0.001 ms."""
    return rounded_ratio(sum(ns_values), len(ns_values), 1_000_000, digits)


def stats_age_ms(us_values):
    ms = [value / 1e3 for value in us_values]
    return percentile(ms, 50), percentile(ms, 95), max(ms), sum(ms) / len(ms)


def edit_distance(left: str, right: str) -> int:
    if len(left) < len(right):
        left, right = right, left
    previous = list(range(len(right) + 1))
    for i, a in enumerate(left, 1):
        current = [i] + [0] * len(right)
        for j, b in enumerate(right, 1):
            current[j] = min(previous[j] + 1, current[j - 1] + 1, previous[j - 1] + (a != b))
        previous = current
    return previous[-1]


def similarity(left: str, right: str) -> float:
    longest = max(len(left), len(right))
    return 0.0 if longest == 0 else 1.0 - edit_distance(left, right) / longest


def fuzzy_best(token: str, ordered_texts):
    """Best similarity of a token against one OCR box or up to 4 consecutive boxes."""
    target = norm(token)
    single = [norm(text) for text in ordered_texts if norm(text)]
    best = 0.0
    for text in single:
        best = max(best, similarity(target, text))
    for start in range(len(single)):
        joined = ""
        for take in range(start, min(start + 4, len(single))):
            joined += single[take]
            if len(joined) > len(target) + 8:
                break
            best = max(best, similarity(target, joined))
    return best


def score_tokens(tokens, ocr_case):
    """Strict normalized-substring recall and fuzzy >=0.85 recall."""
    if ocr_case is None or "error" in ocr_case:
        return None
    text = ocr_case["normalized_text"]
    matched = [token for token in tokens if norm(token) in text]
    missed = [token for token in tokens if norm(token) not in text]
    ordered_texts = [box["text"] for box in ocr_case.get("ordered_boxes", [])]
    if not ordered_texts:
        ordered_texts = list(ocr_case.get("reading_order", []))
    fuzzy_hits = len(matched)
    for token in missed:
        if fuzzy_best(token, ordered_texts) >= 0.85:
            fuzzy_hits += 1
    total = len(tokens)
    return {
        "strict": len(matched) / total if total else None,
        "fuzzy": fuzzy_hits / total if total else None,
        "matched": matched,
        "missed": missed,
    }


def fmt(value, digits=3):
    if value is None:
        return ""
    if isinstance(value, float):
        return f"{value:.{digits}f}"
    return str(value)


def write_csv(path: Path, fieldnames, rows):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=fieldnames, extrasaction="ignore")
        writer.writeheader()
        for row in rows:
            writer.writerow(row)


CONDITION_FIELDS = [
    "condition_id", "scene", "family", "encoding", "frames", "status", "error_kind", "needed", "min_frames",
    "window_span_us", "window_cadence_us", "encoded_width", "encoded_height", "encoded_rgba_bytes", "jpeg_bytes",
    "base64_chars", "data_url_bytes", "image_part_json_bytes", "annotation_count", "annotation_note_bytes",
    "annotation_note_json_bytes", "image_plus_annotation_json_bytes", "repeats_ok",
    "encode_p50_ms", "encode_p95_ms", "encode_max_ms", "jpeg_p50_ms", "jpeg_p95_ms", "jpeg_max_ms",
    "base64_data_url_p50_ms", "base64_data_url_p95_ms", "base64_data_url_max_ms",
    "json_p50_ms", "json_p95_ms", "json_max_ms", "total_p50_ms", "total_p95_ms", "total_max_ms",
    "newest_age_p50_ms", "newest_age_p95_ms", "newest_age_max_ms",
    "oldest_age_p50_ms", "oldest_age_p95_ms", "oldest_age_max_ms",
    "mean_age_p50_ms", "mean_age_p95_ms", "mean_age_max_ms",
    "ocr_total", "ocr_matched_count", "ocr_strict_recall", "ocr_fuzzy_recall", "ocr_box_count", "ocr_elapsed_s",
    "ocr_missed", "ocr_error",
]

POOLED_FIELDS = [
    "encoding", "frames", "status", "scenes_ok", "scenes_rejected", "runs",
    "mean_image_part_json_bytes", "mean_jpeg_bytes", "mean_data_url_bytes", "mean_encoded_rgba_bytes",
    "total_p50_ms", "total_p95_ms", "total_max_ms", "total_mean_ms",
    "encode_p50_ms", "encode_p95_ms", "encode_max_ms", "encode_mean_ms",
    "jpeg_p50_ms", "jpeg_p95_ms", "jpeg_max_ms", "jpeg_mean_ms",
    "base64_data_url_p50_ms", "base64_data_url_p95_ms", "base64_data_url_max_ms", "base64_data_url_mean_ms",
    "json_p50_ms", "json_p95_ms", "json_max_ms", "json_mean_ms",
    "newest_age_p50_ms", "newest_age_p95_ms", "newest_age_max_ms",
    "oldest_age_p50_ms", "oldest_age_p95_ms", "oldest_age_max_ms",
    "mean_age_p50_ms", "mean_age_p95_ms", "mean_age_max_ms",
    "ocr_cases", "ocr_strict_recall_mean", "ocr_strict_recall_min", "ocr_fuzzy_recall_mean", "ocr_fuzzy_recall_min",
]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--measurements", required=True)
    parser.add_argument("--ocr", required=True)
    parser.add_argument("--out-dir", required=True)
    parser.add_argument("--figures", default=None, help="directory for PNG figures (optional)")
    parser.add_argument("--images", default=None, help="PPM directory emitted by bench_dynamic_media (contact sheet)")
    args = parser.parse_args()

    measurements = json.loads(Path(args.measurements).read_text(encoding="utf-8"))
    ocr = json.loads(Path(args.ocr).read_text(encoding="utf-8"))
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    conditions = measurements["conditions"]
    runs = measurements["runs"]
    scene_meta = {scene["name"]: scene for scene in measurements["scenes"]}
    tokens_by_condition = {case["condition_id"]: case["tokens"] for case in measurements.get("ocr_cases", [])}
    ocr_by_condition = {case["condition_id"]: case for case in ocr["cases"]}

    runs_by_condition = {}
    for run in runs:
        runs_by_condition.setdefault(run["condition_id"], []).append(run)

    condition_rows = []
    condition_by_id = {}
    for condition in conditions:
        cid = condition["condition_id"]
        row = dict(condition)
        row["family"] = scene_meta.get(condition.get("scene"), {}).get("family", "")
        condition_by_id[cid] = row
        if condition["status"] == "ok":
            repeats = runs_by_condition.get(cid, [])
            row["repeats_ok"] = len(repeats)
            for field in STAGE_FIELDS:
                p50, p95, maximum, _ = stats_ms([run[field] for run in repeats])
                short = field[:-3]
                row[short + "_p50_ms"] = fmt(p50)
                row[short + "_p95_ms"] = fmt(p95)
                row[short + "_max_ms"] = fmt(maximum)
                if field == "total_ns":
                    row["total_mean_ms"] = mean_ms_text([run[field] for run in repeats])
            for field in AGE_FIELDS:
                p50, p95, maximum, _ = stats_age_ms([run[field] for run in repeats])
                short = field[:-3]
                row[short + "_p50_ms"] = fmt(p50)
                row[short + "_p95_ms"] = fmt(p95)
                row[short + "_max_ms"] = fmt(maximum)
            tokens = tokens_by_condition.get(cid, scene_meta.get(condition["scene"], {}).get("ground_truth_tokens", []))
            ocr_case = ocr_by_condition.get(cid)
            score = score_tokens(tokens, ocr_case)
            if score is not None:
                row["ocr_total"] = len(tokens)
                row["ocr_matched_count"] = len(score["matched"])
                row["ocr_strict_recall"] = fmt(score["strict"], 4)
                row["ocr_fuzzy_recall"] = fmt(score["fuzzy"], 4)
                row["ocr_missed"] = " | ".join(score["missed"])
            if ocr_case is not None and "error" not in ocr_case:
                row["ocr_box_count"] = ocr_case.get("box_count")
                row["ocr_elapsed_s"] = ocr_case.get("elapsed_s")
            elif ocr_case is not None:
                row["ocr_error"] = ocr_case.get("error", "unknown")
        condition_rows.append(row)

    condition_rows.sort(key=lambda row: (SCENES.index(row["scene"]) if row["scene"] in SCENES else 99,
                                          ENCODINGS.index(row["encoding"]) if row["encoding"] in ENCODINGS else 99,
                                          row["frames"]))
    write_csv(out_dir / "summary_conditions.csv", CONDITION_FIELDS, condition_rows)

    # Pooled (scene-mixed) summary per encoding x frame count.
    pooled_rows = []
    pooled = {}
    for encoding in ENCODINGS:
        for frames in [2, 4, 8, 16]:
            matching = [row for row in condition_rows if row["encoding"] == encoding and row["frames"] == frames]
            ok = [row for row in matching if row["status"] == "ok"]
            rejected = [row for row in matching if row["status"] == "rejected"]
            entry = {"encoding": encoding, "frames": frames, "scenes_ok": len(ok), "scenes_rejected": len(rejected)}
            if not ok:
                entry["status"] = "rejected"
                entry["runs"] = 0
                entry["error_kind"] = rejected[0]["error_kind"] if rejected else ""
                entry["min_frames"] = rejected[0]["min_frames"] if rejected else ""
                pooled_rows.append(entry)
                pooled[(encoding, frames)] = entry
                continue
            ok_runs = [run for row in ok for run in runs_by_condition[row["condition_id"]]]
            entry["status"] = "ok"
            entry["runs"] = len(ok_runs)
            for payload_field in ["image_part_json_bytes", "jpeg_bytes", "data_url_bytes", "encoded_rgba_bytes"]:
                values = [row[payload_field] for row in ok]
                entry["mean_" + payload_field] = rounded_ratio(sum(values), len(values), 1, 1)
            for field in STAGE_FIELDS:
                p50, p95, maximum, _ = stats_ms([run[field] for run in ok_runs])
                short = field[:-3]
                entry[short + "_p50_ms"] = fmt(p50)
                entry[short + "_p95_ms"] = fmt(p95)
                entry[short + "_max_ms"] = fmt(maximum)
                entry[short + "_mean_ms"] = mean_ms_text([run[field] for run in ok_runs])
            for field in AGE_FIELDS:
                p50, p95, maximum, _ = stats_age_ms([run[field] for run in ok_runs])
                short = field[:-3]
                entry[short + "_p50_ms"] = fmt(p50)
                entry[short + "_p95_ms"] = fmt(p95)
                entry[short + "_max_ms"] = fmt(maximum)
            strict = [float(row["ocr_strict_recall"]) for row in ok if row.get("ocr_strict_recall", "") != ""]
            fuzzy = [float(row["ocr_fuzzy_recall"]) for row in ok if row.get("ocr_fuzzy_recall", "") != ""]
            entry["ocr_cases"] = len(strict)
            entry["ocr_strict_recall_mean"] = fmt(sum(strict) / len(strict), 3) if strict else ""
            entry["ocr_strict_recall_min"] = fmt(min(strict), 3) if strict else ""
            entry["ocr_fuzzy_recall_mean"] = fmt(sum(fuzzy) / len(fuzzy), 3) if fuzzy else ""
            entry["ocr_fuzzy_recall_min"] = fmt(min(fuzzy), 3) if fuzzy else ""
            pooled_rows.append(entry)
            pooled[(encoding, frames)] = entry
    write_csv(out_dir / "summary_pooled.csv", POOLED_FIELDS, pooled_rows)

    # Token detail at N=8.
    token_rows = []
    for scene in SCENES:
        for encoding in ENCODINGS:
            cid = f"{scene}|{encoding}|8"
            row = condition_by_id.get(cid)
            if not row or row["status"] != "ok":
                continue
            case = ocr_by_condition.get(cid, {})
            token_rows.append({
                "condition_id": cid, "scene": scene, "encoding": encoding, "frames": 8,
                "ocr_total": row.get("ocr_total", ""), "ocr_matched_count": row.get("ocr_matched_count", ""),
                "ocr_strict_recall": row.get("ocr_strict_recall", ""), "ocr_fuzzy_recall": row.get("ocr_fuzzy_recall", ""),
                "ocr_missed": row.get("ocr_missed", ""), "ocr_box_count": case.get("box_count", ""),
                "ocr_reading_order": " | ".join(case.get("reading_order", [])),
            })
    write_csv(out_dir / "summary_tokens_n8.csv", list(token_rows[0].keys()) if token_rows else ["condition_id"], token_rows)

    # ------------------------------------------------------------- tables ----
    def f(row, key):
        return row.get(key, "")

    tables = []
    tables.append("# Generated tables (from raw JSON; do not edit by hand)\n")
    tables.append("## Table 1. N=8 (437.5 ms window), pooled over 6 scenes x 5 repeats: payload and latency\n")
    tables.append("| encoding | image_part_json KiB | jpeg KiB | encode P50 ms | jpeg P50 ms | base64+url P50 ms | json P50 ms | total P50 ms | total P95 ms | total max ms | newest age P50 ms | oldest age P50 ms | OCR strict recall, scene-equal mean (min) |")
    tables.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|")
    for encoding in ENCODINGS:
        entry = pooled.get((encoding, 8))
        if not entry or entry.get("status") != "ok":
            continue
        tables.append("| {} | {:.1f} | {:.1f} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} ({}) |".format(
            encoding,
            float(entry["mean_image_part_json_bytes"]) / 1024,
            float(entry["mean_jpeg_bytes"]) / 1024,
            entry.get("encode_p50_ms", ""), entry.get("jpeg_p50_ms", ""), entry.get("base64_data_url_p50_ms", ""),
            entry.get("json_p50_ms", ""), entry.get("total_p50_ms", ""), entry.get("total_p95_ms", ""),
            entry.get("total_max_ms", ""), entry.get("newest_age_p50_ms", ""), entry.get("oldest_age_p50_ms", ""),
            entry.get("ocr_strict_recall_mean", ""), entry.get("ocr_strict_recall_min", "")))

    tables.append("\n## Table 2. N=8 total latency P50 ms (P95 in parentheses), scene x encoding\n")
    tables.append("| scene | " + " | ".join(ENCODINGS) + " |")
    tables.append("|---|" + "---:|" * len(ENCODINGS))
    for scene in SCENES:
        cells = []
        for encoding in ENCODINGS:
            row = condition_by_id.get(f"{scene}|{encoding}|8")
            if row and row["status"] == "ok":
                cells.append(f"{row['total_p50_ms']} ({row['total_p95_ms']})")
            else:
                cells.append("-")
        tables.append(f"| {scene} | " + " | ".join(cells) + " |")

    tables.append("\n## Table 3. N=8 encoded image part KiB, scene x encoding (mean_image_part_json_bytes/1024)\n")
    tables.append("| scene | " + " | ".join(ENCODINGS) + " |")
    tables.append("|---|" + "---:|" * len(ENCODINGS))
    for scene in SCENES:
        cells = []
        for encoding in ENCODINGS:
            row = condition_by_id.get(f"{scene}|{encoding}|8")
            cells.append(f"{int(row['image_part_json_bytes']) / 1024:.1f}" if row and row["status"] == "ok" else "-")
        tables.append(f"| {scene} | " + " | ".join(cells) + " |")

    tables.append("\n## Table 4. N=8 strict token recall, scene x encoding\n")
    tables.append("| scene | " + " | ".join(ENCODINGS) + " |")
    tables.append("|---|" + "---:|" * len(ENCODINGS))
    for scene in SCENES:
        cells = []
        for encoding in ENCODINGS:
            row = condition_by_id.get(f"{scene}|{encoding}|8")
            cells.append(row.get("ocr_strict_recall", "-") if row else "-")
        tables.append(f"| {scene} | " + " | ".join(cells) + " |")

    tables.append("\n## Table 5. Mean strict / fuzzy token recall across valid scenes, encoding x frame count\n")
    tables.append("| encoding | " + " | ".join(f"N={n}" for n in [2, 4, 8, 16]) + " |")
    tables.append("|---|" + "---:|" * 4)
    for encoding in ENCODINGS:
        cells = []
        for n in [2, 4, 8, 16]:
            entry = pooled.get((encoding, n))
            if entry and entry.get("status") == "ok":
                cells.append(f"{entry['ocr_strict_recall_mean']} / {entry['ocr_fuzzy_recall_mean']} ({entry['ocr_cases']})")
            else:
                cells.append("rejected")
        tables.append(f"| {encoding} | " + " | ".join(cells) + " |")

    tables.append("\n## Table 6. Valid / rejected conditions by frames and encoding\n")
    tables.append("| encoding | N=2 | N=4 | N=8 | N=16 |")
    tables.append("|---|---|---|---|---|")
    for encoding in ENCODINGS:
        cells = []
        for n in [2, 4, 8, 16]:
            entry = pooled.get((encoding, n))
            cells.append("ok" if entry and entry.get("status") == "ok" else ("rejected: TooFewFrames" if entry else "-"))
        tables.append(f"| {encoding} | " + " | ".join(cells) + " |")

    tables.append("\n## Table 7. True arithmetic mean per-stage ms at N=8 (6 scenes x 5 repeats; components sum to total before rounding)\n")
    tables.append("| encoding | encode | jpeg | base64+url | json | total mean |")
    tables.append("|---|---:|---:|---:|---:|---:|")
    for encoding in ENCODINGS:
        entry = pooled.get((encoding, 8))
        if not entry or entry.get("status") != "ok":
            continue
        tables.append("| {} | {} | {} | {} | {} | {} |".format(
            encoding, entry.get("encode_mean_ms", ""), entry.get("jpeg_mean_ms", ""),
            entry.get("base64_data_url_mean_ms", ""), entry.get("json_mean_ms", ""), entry.get("total_mean_ms", "")))

    tables.append("\nEach cell in Table 7 is the true arithmetic mean over the 30 N=8 runs (6 scenes x 5 repeats), not a P50.  All timing means are computed from the exact integer-nanosecond sum (no float accumulation) and rounded half up (ROUND_HALF_UP) to 0.001 ms; payload byte means also use integer sums and round half up to 0.1 B.  Displayed components can still differ from the displayed total by +/-0.001 ms from rounding only.  P50/P95/max remain in Tables 1-2 and summary_pooled.csv.\n")
    (out_dir / "report_tables.md").write_text("\n".join(tables).rstrip("\n") + "\n", encoding="utf-8")
    print("wrote summary_conditions.csv, summary_pooled.csv, summary_tokens_n8.csv, report_tables.md to", out_dir)

    # ------------------------------------------------------------ figures ---
    if args.figures:
        figures = Path(args.figures)
        figures.mkdir(parents=True, exist_ok=True)
        make_figures(pooled, condition_by_id, figures, args.images)


def make_figures(pooled, condition_by_id, figures: Path, images_dir):
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    colors = {
        "raw": "#111827", "flow": "#2563eb", "rgb": "#dc2626", "rank": "#7c3aed", "slit": "#0891b2",
        "boxes": "#d97706", "glyph": "#16a34a", "trail": "#db2777", "grid": "#4b5563",
    }
    frames_values = [2, 4, 8, 16]
    plt.rcParams.update({"font.size": 9, "axes.grid": True, "grid.alpha": 0.25, "figure.dpi": 140})

    # 1. Payload bytes per image part vs frame count.
    fig, ax = plt.subplots(figsize=(8.0, 4.8))
    for encoding in ENCODINGS:
        xs, ys = [], []
        for n in frames_values:
            entry = pooled.get((encoding, n))
            if entry and entry.get("status") == "ok":
                xs.append(n)
                ys.append(float(entry["mean_image_part_json_bytes"]) / 1024)
        ax.plot(xs, ys, marker="o", color=colors[encoding], label=encoding, linewidth=1.8)
    ax.set_xscale("log", base=2)
    ax.set_xticks(frames_values, [str(n) for n in frames_values])
    ax.set_xlabel("sampled frames in the window (16 Hz -> N-1 gaps of 62.5 ms)")
    ax.set_ylabel("KiB per input_image JSON part")
    ax.set_title("Payload on the wire: JPEG q90 + base64 + JSON, mean of 6 scenes")
    ax.legend(ncol=3, fontsize=8, loc="upper left")
    fig.tight_layout()
    fig.savefig(figures / "payload-by-frames.png")
    plt.close(fig)

    # 2. Pooled total latency P50 vs frame count.
    fig, ax = plt.subplots(figsize=(8.0, 4.8))
    for encoding in ENCODINGS:
        xs, ys = [], []
        for n in frames_values:
            entry = pooled.get((encoding, n))
            if entry and entry.get("status") == "ok":
                xs.append(n)
                ys.append(float(entry["total_p50_ms"]))
        ax.plot(xs, ys, marker="o", color=colors[encoding], label=encoding, linewidth=1.8)
    ax.set_xscale("log", base=2)
    ax.set_xticks(frames_values, [str(n) for n in frames_values])
    ax.set_xlabel("sampled frames in the window")
    ax.set_ylabel("total P50 (ms), encode + JPEG + base64/url + JSON")
    ax.set_title("Request-ready P50 latency (pooled across 6 scenes x 5 repeats)")
    ax.legend(ncol=3, fontsize=8, loc="upper left")
    fig.tight_layout()
    fig.savefig(figures / "latency-by-frames.png")
    plt.close(fig)

    # 3. Mean stage breakdown at N=8.
    fig, ax = plt.subplots(figsize=(8.2, 4.6))
    rows = []
    for encoding in ENCODINGS:
        entry = pooled.get((encoding, 8))
        if not entry or entry.get("status") != "ok":
            continue
        rows.append((encoding, entry))
    rows.sort(key=lambda item: float(item[1]["total_mean_ms"]), reverse=True)
    y = list(range(len(rows)))
    stage_values = []
    for key in ["encode_mean_ms", "jpeg_mean_ms", "base64_data_url_mean_ms", "json_mean_ms"]:
        stage_values.append([float(entry.get(key, 0) or 0) for _, entry in rows])
    names = ["media::encode::encode", "encode_jpeg q90", "base64 + data URL", "input_image JSON"]
    stage_colors = ["#2563eb", "#f59e0b", "#10b981", "#6b7280"]
    left = [0.0] * len(rows)
    for values, name, color in zip(stage_values, names, stage_colors):
        ax.barh(y, values, left=left, color=color, label=name, height=0.65)
        left = [a + b for a, b in zip(left, values)]
    ax.set_yticks(y, [encoding for encoding, _ in rows])
    ax.set_xlabel("mean ms at N=8 (6 scenes x 5 repeats)")
    ax.set_title("Mean request-ready latency by stage at N=8: JPEG+base64 often dominates")
    ax.legend(fontsize=8, loc="lower right")
    fig.tight_layout()
    fig.savefig(figures / "latency-components-n8.png")
    plt.close(fig)

    # 4. Strict token recall heatmap at N=8.
    import numpy as np

    matrix = np.full((len(ENCODINGS), len(SCENES)), np.nan)
    for i, encoding in enumerate(ENCODINGS):
        for j, scene in enumerate(SCENES):
            row = condition_by_id.get(f"{scene}|{encoding}|8")
            if row and row["status"] == "ok" and row.get("ocr_strict_recall", "") != "":
                matrix[i, j] = float(row["ocr_strict_recall"])
    fig, ax = plt.subplots(figsize=(8.4, 4.6))
    cmap = matplotlib.colormaps["RdYlGn"].copy()
    cmap.set_bad("#d1d5db")
    image = ax.imshow(matrix, cmap=cmap, vmin=0.0, vmax=1.0, aspect="auto")
    ax.set_xticks(range(len(SCENES)), SCENES, rotation=20, ha="right")
    ax.set_yticks(range(len(ENCODINGS)), ENCODINGS)
    for i in range(len(ENCODINGS)):
        for j in range(len(SCENES)):
            if not np.isnan(matrix[i, j]):
                ax.text(j, i, f"{matrix[i, j]:.2f}", ha="center", va="center", fontsize=8,
                        color="black" if matrix[i, j] < 0.65 or matrix[i, j] > 0.25 else "white")
    ax.set_title("EasyOCR strict token recall at N=8 (reading-order text, normalized)")
    fig.colorbar(image, ax=ax, label="recall")
    fig.tight_layout()
    fig.savefig(figures / "recall-heatmap-n8.png")
    plt.close(fig)

    # 5. Mean strict token recall vs frame count.
    fig, ax = plt.subplots(figsize=(8.0, 4.8))
    for encoding in ENCODINGS:
        xs, ys = [], []
        for n in frames_values:
            entry = pooled.get((encoding, n))
            if entry and entry.get("status") == "ok" and entry.get("ocr_strict_recall_mean", "") != "":
                xs.append(n)
                ys.append(float(entry["ocr_strict_recall_mean"]))
        ax.plot(xs, ys, marker="o", color=colors[encoding], label=encoding, linewidth=1.8)
    ax.set_xscale("log", base=2)
    ax.set_xticks(frames_values, [str(n) for n in frames_values])
    ax.set_xlabel("sampled frames in the window")
    ax.set_ylabel("mean strict token recall across valid scenes")
    ax.set_ylim(-0.03, 1.03)
    ax.set_title("EasyOCR strict token recall vs window size (mean over valid scenes)")
    ax.legend(ncol=3, fontsize=8, loc="lower left")
    fig.tight_layout()
    fig.savefig(figures / "recall-by-frames.png")
    plt.close(fig)

    # 6. Contact sheet from the emitted PPMs (before JPEG): progress scene, N=8.
    if images_dir:
        from PIL import Image

        sheet_scene = "progress"
        fig, axes = plt.subplots(3, 3, figsize=(11.5, 7.4))
        for index, encoding in enumerate(ENCODINGS):
            ax = axes[index // 3][index % 3]
            path = Path(images_dir) / f"{sheet_scene}__{encoding}__n8.ppm"
            if path.exists():
                with Image.open(path) as image:
                    ax.imshow(image.convert("RGB"))
                ax.set_title(f"{encoding} (N=8)", fontsize=11)
            else:
                ax.set_title(f"{encoding}: missing PPM", fontsize=11)
            ax.set_axis_off()
        fig.suptitle("Synthetic progress scene at N=8: the nine encode() outputs before JPEG q90", fontsize=13)
        fig.tight_layout(rect=[0, 0, 1, 0.95])
        fig.savefig(figures / "contact-sheet-progress-n8.png")
        plt.close(fig)
    print("wrote figures to", figures)


if __name__ == "__main__":
    main()
