#!/usr/bin/env python3
"""Aggregate raw_request_budget.json (bench_dynamic_media_request) into CSVs and tables.

Input: the unmodified JSON written by the Rust example through a real Host/HTTP backend.
Outputs in --out-dir:
  summary_request_budget.csv        one row per condition (32): delivered/dropped counts,
                                    exact body byte range, degradation, P50/P95/max of
                                    dispatch, assembly+serialization, settle, and ages;
                                    per-delivered-image age P50/max lists
  summary_request_budget_runs.csv   one row per measured run (160), flat fields
  report_tables_request.md          generated numeric tables for the checkpoint report

P50/P95 use linear interpolation over the 5 repeats (same helper as analyze.py).
All ages are capture-to-request-body-ready (body_seen_us inside HttpBackend::open).
"""
from __future__ import annotations

import argparse
import csv
import json
import math
from collections import defaultdict
from pathlib import Path


def percentile(values, q):
    if not values:
        return None
    ordered = sorted(values)
    k = (len(ordered) - 1) * q / 100.0
    lo = int(math.floor(k))
    hi = min(lo + 1, len(ordered) - 1)
    return ordered[lo] + (ordered[hi] - ordered[lo]) * (k - lo)


def stats(values):
    return {
        "min": min(values),
        "p50": percentile(values, 50),
        "p95": percentile(values, 95),
        "max": max(values),
        "mean": sum(values) / len(values),
    }


def ms_stats(us_values):
    return {key: value / 1000.0 for key, value in stats(us_values).items()}


def f3(value):
    return "" if value is None else f"{value:.3f}"


def f2(value):
    return "" if value is None else f"{value:.2f}"


def money(value):
    return f"{int(value):,}"


def write_csv(path: Path, fieldnames, rows):
    with path.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=fieldnames, extrasaction="ignore")
        writer.writeheader()
        writer.writerows(rows)


def budget_label(row):
    source = row["budget_source"]
    trigger = row["trigger_max_images"]
    host = row["host_max_images"]
    if source == "trigger":
        return "unlimited" if trigger is None else f"trigger {trigger}"
    if source == "host":
        return f"host {host}"
    return f"trigger {trigger} + host {host} -> {row['effective_max_images']}"


def build_summary(raw):
    by = defaultdict(list)
    for run in raw["runs"]:
        by[run["condition_id"]].append(run)
    rows = []
    for condition in raw["conditions"]:
        runs = by[condition["condition_id"]]
        assert runs, condition["condition_id"]
        delivered = runs[0]["image_count"]
        dropped = runs[0]["dropped_count"]
        for run in runs:
            assert run["image_count"] == delivered and run["dropped_count"] == dropped
            assert run["delivered_candidates"] == runs[0]["delivered_candidates"]
            assert run["delivered_end_frames"] == runs[0]["delivered_end_frames"]
            assert len(run["image_ages_us"]) == delivered
            if dropped:
                assert run["degraded"] == [f"the capture budget dropped {dropped} oldest unpinned image(s)"], run["condition_id"]
            else:
                assert run["degraded"] == [], run["condition_id"]
        bodies = [run["body_bytes"] for run in runs]
        reasons = sorted({reason for run in runs for reason in run.get("degraded", [])})
        degraded_runs = sum(1 for run in runs if run.get("degraded"))
        per_image_p50 = []
        per_image_max = []
        for index in range(delivered):
            ages = [run["image_ages_us"][index] / 1000.0 for run in runs]
            per_image_p50.append(f2(percentile(ages, 50)))
            per_image_max.append(f2(max(ages)))
        row = {
            "condition_id": condition["condition_id"],
            "scene": condition["scene"],
            "encoding": condition["encoding"],
            "requested_images": condition["requested_images"],
            "budget_source": condition["budget_source"],
            "trigger_max_images": condition["trigger_max_images"],
            "host_max_images": condition["host_max_images"],
            "effective_max_images": condition["effective_max_images"],
            "expected_delivered_images": condition["expected_delivered_images"],
            "repeats": len(runs),
            "delivered_images": delivered,
            "dropped_images": dropped,
            "drop_fraction": f3(dropped / condition["requested_images"]),
            "body_bytes_min": min(bodies),
            "body_bytes_max": max(bodies),
            "body_bytes_median": percentile(bodies, 50),
            "body_bytes_observed": str(min(bodies)) if min(bodies) == max(bodies) else f"{min(bodies)}-{max(bodies)}",
            "content_parts": runs[0]["content_parts"],
            "image_url_bytes": runs[0]["image_url_bytes"],
            "degraded_reason": " | ".join(reasons),
            "degraded_runs": degraded_runs,
            "delivered_candidate_indices": ";".join(map(str, runs[0]["delivered_candidates"])),
            "delivered_end_frames": ";".join(map(str, runs[0]["delivered_end_frames"])),
            "delivered_window_start_frames": ";".join(map(str, runs[0]["delivered_window_start_frames"])),
            "image_age_ms_p50_list": ";".join(per_image_p50),
            "image_age_ms_max_list": ";".join(per_image_max),
            "round_input_tokens_median": percentile([run["round_input_tokens"] for run in runs], 50),
            "round_total_tokens_median": percentile([run["round_total_tokens"] for run in runs], 50),
            "round_blocks_median": percentile([run["round_blocks"] for run in runs], 50),
        }
        for key, field in [("dispatch_ms", "dispatch_us"), ("assembly_serialization_ms", "assembly_serialization_us"), ("settle_ms", "settle_us")]:
            for stat, value in ms_stats([run[field] for run in runs]).items():
                row[f"{key}_{stat}"] = f"{value:.3f}"
        for key, field in [("newest_age_ms", "newest_age_us"), ("oldest_image_age_ms", "oldest_image_age_us"), ("oldest_underlying_frame_age_ms", "oldest_underlying_frame_age_us")]:
            for stat, value in ms_stats([run[field] for run in runs]).items():
                row[f"{key}_{stat}"] = f"{value:.3f}"
        rows.append(row)
    return rows


def run_rows(raw):
    conditions = {condition["condition_id"]: condition for condition in raw["conditions"]}
    rows = []
    for run in raw["runs"]:
        condition = conditions[run["condition_id"]]
        row = {key: condition.get(key) for key in ["scene", "encoding", "requested_images", "budget_source", "trigger_max_images", "host_max_images", "effective_max_images", "expected_delivered_images"]}
        for key in run:
            if key in ("round_media", "degraded", "delivered_candidates", "delivered_end_frames", "delivered_window_start_frames", "image_ages_us"):
                continue
            row[key] = run[key]
        row["degraded"] = " | ".join(run.get("degraded", []))
        row["delivered_candidates"] = ";".join(map(str, run["delivered_candidates"]))
        row["delivered_end_frames"] = ";".join(map(str, run["delivered_end_frames"]))
        row["delivered_window_start_frames"] = ";".join(map(str, run["delivered_window_start_frames"]))
        row["image_ages_us_list"] = ";".join(map(str, run["image_ages_us"]))
        row["image_ages_ms_list"] = ";".join(f2(value / 1000.0) for value in run["image_ages_us"])
        for key, field in [("dispatch_ms", "dispatch_us"), ("assembly_serialization_ms", "assembly_serialization_us"), ("settle_ms", "settle_us"), ("newest_age_ms", "newest_age_us"), ("oldest_image_age_ms", "oldest_image_age_us"), ("oldest_underlying_frame_age_ms", "oldest_underlying_frame_age_us"), ("stage_to_body_ms", "stage_to_body_us")]:
            source_value = run[field] if field in run else max(0, run["body_seen_us"] - run["stage_now_us"])
            row[key] = f3(source_value / 1000.0)
        rows.append(row)
    return rows


def render_tables(raw, summary):
    lines = ["# Generated request-level tables (from raw_request_budget.json; do not edit by hand)", ""]
    lines.append(f"Scene: {raw['meta']['scene']}; encodings: raw and grid; JPEG q{raw['meta']['jpeg_quality']}; "
                 f"{raw['meta']['warmups_per_config']} warmup + {raw['meta']['repeats']} measured fresh-Host runs per condition. "
                 "All B are exact req.body UTF-8 bytes seen by HttpBackend::open; ms values are P50 over repeats unless noted.")
    lines.append("")
    lines.append("## Table R1. K=8 request-level max_images: trigger matrix and host confirmation")
    lines.append("")
    lines.append("| encoding | budget setting | delivered/K | dropped | request JSON bytes | dispatch P50 ms | assembly+serial. P50 (P95) ms | newest age P50 ms | oldest image age P50 ms | oldest sampled-frame age P50 ms | degraded reason |")
    lines.append("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|")
    for encoding in ["raw", "grid"]:
        selected = [row for row in summary if row["encoding"] == encoding and row["requested_images"] == 8]
        order = {"trigger": 0, "host": 1, "both": 2}
        selected.sort(key=lambda row: (order[row["budget_source"]], 0 if row["trigger_max_images"] is None else row["trigger_max_images"], 0 if row["host_max_images"] is None else row["host_max_images"]))
        for row in selected:
            reason = row["degraded_reason"] if row["degraded_reason"] else "-"
            reason = reason.replace(" | ", "; ")
            lines.append(f"| {encoding} | {budget_label(row)} | {row['delivered_images']}/{row['requested_images']} | {row['dropped_images']} | {row['body_bytes_observed']} | "
                         f"{row['dispatch_ms_p50']} | {row['assembly_serialization_ms_p50']} ({row['assembly_serialization_ms_p95']}) | {row['newest_age_ms_p50']} | "
                         f"{row['oldest_image_age_ms_p50']} | {row['oldest_underlying_frame_age_ms_p50']} | {reason} |")
    lines.append("")
    lines.append("## Table R2. Trigger capture.budget.max_images full matrix (K=2/4/8 x unlimited/2/4/8)")
    lines.append("")
    lines.append("| encoding | K | max_images | delivered | dropped | request JSON bytes | content parts | dispatch P50/P95 ms | assembly+serial. P50/P95 ms | settle P50 ms | newest age P50 ms | oldest image age P50 ms | oldest sampled-frame age P50 ms | degradation |")
    lines.append("|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|")
    for encoding in ["raw", "grid"]:
        for k in [2, 4, 8]:
            for label in ["trigger=unlimited", "trigger=2", "trigger=4", "trigger=8"]:
                row = next(row for row in summary if row["encoding"] == encoding and row["requested_images"] == k and row["budget_source"] == "trigger" and (row["condition_id"].endswith("|" + label)))
                limit = "unlimited" if row["trigger_max_images"] is None else str(row["trigger_max_images"])
                deg = row["degraded_reason"] or "-"
                lines.append(f"| {encoding} | {k} | {limit} | {row['delivered_images']}/{k} | {row['dropped_images']} | {row['body_bytes_observed']} | {row['content_parts']} | "
                             f"{row['dispatch_ms_p50']}/{row['dispatch_ms_p95']} | {row['assembly_serialization_ms_p50']}/{row['assembly_serialization_ms_p95']} | {row['settle_ms_p50']} | "
                             f"{row['newest_age_ms_p50']} | {row['oldest_image_age_ms_p50']} | {row['oldest_underlying_frame_age_ms_p50']} | {deg} |")
    lines.append("")
    lines.append("## Table R3. Per-delivered-image frame age at request body ready, P50 ms (max ms)")
    lines.append("")
    lines.append("Delivered images only; candidate index is the 0-based staged order (oldest first). raw candidate extent is its endpoint frame; grid extent is endpoint-3..endpoint.")
    lines.append("")
    lines.append("| encoding | K | max_images | delivered candidate indices | delivered endpoints | image ages P50 ms by delivered position (max ms) |")
    lines.append("|---|---:|---|---|---|---|")
    for encoding in ["raw", "grid"]:
        for k in [2, 4, 8]:
            for label in ["trigger=unlimited", "trigger=2", "trigger=4", "trigger=8"]:
                row = next(row for row in summary if row["encoding"] == encoding and row["requested_images"] == k and row["budget_source"] == "trigger" and row["condition_id"].endswith("|" + label))
                limit = "unlimited" if row["trigger_max_images"] is None else str(row["trigger_max_images"])
                p50s = row["image_age_ms_p50_list"].split(";") if row["image_age_ms_p50_list"] else []
                maxs = row["image_age_ms_max_list"].split(";") if row["image_age_ms_max_list"] else []
                ages = ", ".join(f"{p50} ({mx})" for p50, mx in zip(p50s, maxs))
                lines.append(f"| {encoding} | {k} | {limit} | {row['delivered_candidate_indices']} | {row['delivered_end_frames']} | {ages} |")
    lines.append("")
    return "\n".join(lines).rstrip("\n") + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--request", required=True, help="raw_request_budget.json written by bench_dynamic_media_request")
    parser.add_argument("--out-dir", required=True)
    args = parser.parse_args()
    raw = json.loads(Path(args.request).read_text(encoding="utf-8"))
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    summary = build_summary(raw)
    runs = run_rows(raw)
    summary_fields = list(summary[0].keys())
    write_csv(out / "summary_request_budget.csv", summary_fields, summary)
    write_csv(out / "summary_request_budget_runs.csv", list(runs[0].keys()), runs)
    (out / "report_tables_request.md").write_text(render_tables(raw, summary), encoding="utf-8")
    print("conditions", len(summary), "runs", len(runs), "->", out)


if __name__ == "__main__":
    main()