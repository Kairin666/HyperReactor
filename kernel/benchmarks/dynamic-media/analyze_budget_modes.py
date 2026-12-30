#!/usr/bin/env python3
"""Aggregate raw_budget_modes.json (bench_dynamic_media_budget) into CSV/tables.

This is the follow-up to analyze_request.py for the transferable budget tooling:
  max_bytes, max_tokens, pinned=true and simultaneous trigger/host budgets.
The raw file is produced by a real Host + offline HttpBackend Recorder and each run
reads the actual serialized req.body. This analyzer:
  - verifies every non-null max_bytes/max_tokens threshold is an exact suffix sum of
    candidate data-URL bytes / Host visual token estimates stored in meta;
  - verifies the candidate metadata (URL bytes, image tokens) against the raw arrays;
  - compares actual delivery order/image count/dropped/degraded against expectations
    (mismatches are retained and flagged, not hidden);
  - computes body bytes, delivered tokens, ages and within-budget checks;
  - writes summary_budget_modes.csv (one row per condition),
    summary_budget_modes_runs.csv (flat 160 runs) and report_tables_budget_modes.md.

P50 is linear interpolation over 5 repeats; ages are capture-to-request-ready (body_seen_us
inside Recorder::open minus synthetic captured_us). No model/queue time included.
"""
from __future__ import annotations

import argparse
import csv
import json
import math
from collections import defaultdict
from pathlib import Path

FAMILIES = ["max_bytes", "max_tokens", "pinned", "combo"]
ENC = ["raw", "grid"]


def percentile(values, q):
    if not values:
        return None
    ordered = sorted(values)
    k = (len(ordered) - 1) * q / 100.0
    lo = int(math.floor(k))
    hi = min(lo + 1, len(ordered) - 1)
    return ordered[lo] + (ordered[hi] - ordered[lo]) * (k - lo)


def f3(value):
    return "" if value is None else f"{value:.3f}"


def f2(value):
    return "" if value is None else f"{value:.2f}"


def ms_stats(us_values):
    ms = [value / 1000.0 for value in us_values]
    return {"p50": percentile(ms, 50), "max": max(ms), "min": min(ms)}


def suffix_sums(costs):
    return {sum(costs[-m:]) for m in range(1, len(costs) + 1)}


def write_csv(path: Path, fieldnames, rows):
    with path.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=fieldnames, extrasaction="ignore")
        writer.writeheader()
        writer.writerows(rows)


def build_summary(raw):
    by = defaultdict(list)
    for run in raw["runs"]:
        by[run["condition_id"]].append(run)
    costs = {item["encoding"]: item for item in raw["meta"]["candidate_costs"]}
    checks = {"threshold_checks": 0, "threshold_bad": [], "candidate_meta_checked": 0}
    rows = []
    for condition in raw["conditions"]:
        runs = by[condition["condition_id"]]
        enc = condition["encoding"]
        cost = costs[enc]
        if len(cost["data_url_bytes"]) != condition["requested_images"] or len(cost["visual_tokens"]) != condition["requested_images"]:
            raise AssertionError("candidate cost length mismatch " + condition["condition_id"])
        checks["candidate_meta_checked"] += 1
        # Thresholds must be exact suffix sums of the frozen candidate costs (or None).
        for field, values in [("max_bytes", cost["data_url_bytes"]), ("max_tokens", cost["visual_tokens"])]:
            allowed = suffix_sums(values)
            for prefix in ["trigger_", "host_", "effective_"]:
                key = prefix + field
                if condition.get(key) is not None:
                    checks["threshold_checks"] += 1
                    if condition[key] not in allowed:
                        checks["threshold_bad"].append((condition["condition_id"], key, condition[key], sorted(allowed)))
        # Single-budget cases must use the suffix sum of the intended delivered tail.
        if condition["family"] in ("max_bytes", "max_tokens"):
            field = "max_bytes" if condition["family"] == "max_bytes" else "max_tokens"
            intended = int(condition["case"][1:])
            values = cost["data_url_bytes"] if field == "max_bytes" else cost["visual_tokens"]
            if condition["trigger_" + field] != sum(values[-intended:]):
                checks["threshold_bad"].append((condition["condition_id"], "intended_sum", condition["trigger_" + field]))

        delivered = runs[0]["delivered_candidates"]
        for run in runs:
            assert run["delivered_candidates"] == delivered, run["condition_id"]
            assert run["image_count"] == len(delivered) == len(run["image_ages_us"]), run["condition_id"]
            assert run["image_count"] + run["dropped_count"] == condition["requested_images"], run["condition_id"]
        state_fields = ["body_bytes", "image_url_bytes", "content_parts", "image_count", "dropped_count",
                        "delivered_candidates", "delivered_end_frames", "delivered_window_start_frames",
                        "round_input_tokens", "round_total_tokens", "round_blocks", "pinned_delivered", "pinned_outside_delivered"]
        for field in state_fields:
            assert all(run[field] == runs[0][field] for run in runs), (condition["condition_id"], field)

        bodies = [run["body_bytes"] for run in runs]
        reasons = list(dict.fromkeys(reason for run in runs for reason in run.get("degraded", [])))
        delivered_visual_tokens = sum(cost["visual_tokens"][index] for index in delivered)
        eff_img = condition.get("effective_max_images")
        eff_bytes = condition.get("effective_max_bytes")
        eff_tokens = condition.get("effective_max_tokens")
        over = []
        if eff_img is not None and len(delivered) > eff_img:
            over.append("images")
        if eff_bytes is not None and runs[0]["image_url_bytes"] > eff_bytes:
            over.append("bytes")
        if eff_tokens is not None and delivered_visual_tokens > eff_tokens:
            over.append("tokens")
        age_new = ms_stats([run["newest_age_us"] for run in runs])
        age_old = ms_stats([run["oldest_image_age_us"] for run in runs])
        age_under = ms_stats([run["oldest_underlying_frame_age_us"] for run in runs])
        per_image_p50 = []
        per_image_max = []
        for index in range(len(delivered)):
            values = [run["image_ages_us"][index] / 1000.0 for run in runs]
            per_image_p50.append(f2(percentile(values, 50)))
            per_image_max.append(f2(max(values)))
        row = {
            "condition_id": condition["condition_id"],
            "family": condition["family"], "case": condition["case"], "scene": condition["scene"], "encoding": enc,
            "requested_images": condition["requested_images"],
            "trigger_max_images": condition.get("trigger_max_images"), "trigger_max_bytes": condition.get("trigger_max_bytes"),
            "trigger_max_tokens": condition.get("trigger_max_tokens"),
            "host_max_images": condition.get("host_max_images"), "host_max_bytes": condition.get("host_max_bytes"),
            "host_max_tokens": condition.get("host_max_tokens"),
            "effective_max_images": eff_img, "effective_max_bytes": eff_bytes, "effective_max_tokens": eff_tokens,
            "pinned_candidates": ";".join(map(str, condition["pinned_candidates"])),
            "expected_delivered_candidates": ";".join(map(str, condition["expected_delivered_candidates"])),
            "expected_image_count": condition["expected_image_count"],
            "expected_over_budget": condition["expected_over_budget"],
            "repeats": len(runs),
            "delivered_candidates": ";".join(map(str, delivered)),
            "delivered_end_frames": ";".join(map(str, runs[0]["delivered_end_frames"])),
            "delivered_window_start_frames": ";".join(map(str, runs[0]["delivered_window_start_frames"])),
            "image_count": runs[0]["image_count"], "dropped_count": runs[0]["dropped_count"],
            "expected_matches_all": all(run["expected_matches"] for run in runs),
            "actual_within_max_images": eff_img is None or len(delivered) <= eff_img,
            "actual_within_max_bytes": eff_bytes is None or runs[0]["image_url_bytes"] <= eff_bytes,
            "actual_within_max_tokens": eff_tokens is None or delivered_visual_tokens <= eff_tokens,
            "actual_over_budget_which": ",".join(over),
            "delivered_visual_tokens": delivered_visual_tokens,
            "image_url_bytes": runs[0]["image_url_bytes"],
            "body_bytes_min": min(bodies), "body_bytes_max": max(bodies), "body_bytes_median": percentile(bodies, 50),
            "body_bytes_observed": str(min(bodies)) if min(bodies) == max(bodies) else f"{min(bodies)}-{max(bodies)}",
            "content_parts": runs[0]["content_parts"],
            "degraded_reason": " | ".join(reasons),
            "degraded_count": len(runs[0].get("degraded", [])),
            "pinned_delivered": ";".join(map(str, runs[0]["pinned_delivered"])),
            "pinned_outside_delivered": ";".join(map(str, runs[0]["pinned_outside_delivered"])),
            "round_input_tokens": percentile([run["round_input_tokens"] for run in runs], 50),
            "round_total_tokens": percentile([run["round_total_tokens"] for run in runs], 50),
            "round_blocks": percentile([run["round_blocks"] for run in runs], 50),
            "newest_age_ms_p50": f3(age_new["p50"]), "newest_age_ms_max": f3(age_new["max"]),
            "oldest_image_age_ms_p50": f3(age_old["p50"]), "oldest_image_age_ms_max": f3(age_old["max"]),
            "oldest_underlying_frame_age_ms_p50": f3(age_under["p50"]), "oldest_underlying_frame_age_ms_max": f3(age_under["max"]),
            "image_age_ms_p50_list": ";".join(per_image_p50),
            "image_age_ms_max_list": ";".join(per_image_max),
        }
        rows.append(row)
    return rows, checks


RUN_FIELDS = None


def run_rows(raw):
    conditions = {condition["condition_id"]: condition for condition in raw["conditions"]}
    rows = []
    for run in raw["runs"]:
        c = conditions[run["condition_id"]]
        row = {
            "condition_id": run["condition_id"], "family": c["family"], "case": c["case"], "scene": c["scene"],
            "encoding": c["encoding"], "requested_images": c["requested_images"],
            "trigger_max_images": c.get("trigger_max_images"), "trigger_max_bytes": c.get("trigger_max_bytes"),
            "trigger_max_tokens": c.get("trigger_max_tokens"), "host_max_images": c.get("host_max_images"),
            "host_max_bytes": c.get("host_max_bytes"), "host_max_tokens": c.get("host_max_tokens"),
            "pinned_candidates": ";".join(map(str, c["pinned_candidates"])),
            "expected_delivered_candidates": ";".join(map(str, c["expected_delivered_candidates"])),
        }
        for key, value in run.items():
            if key in ("condition_id", "degraded", "delivered_candidates", "delivered_end_frames", "delivered_window_start_frames", "image_ages_us", "pinned_delivered", "pinned_outside_delivered"):
                continue
            row[key] = value
        row["degraded"] = " | ".join(run.get("degraded", []))
        row["delivered_candidates"] = ";".join(map(str, run["delivered_candidates"]))
        row["delivered_end_frames"] = ";".join(map(str, run["delivered_end_frames"]))
        row["delivered_window_start_frames"] = ";".join(map(str, run["delivered_window_start_frames"]))
        row["image_ages_us_list"] = ";".join(map(str, run["image_ages_us"]))
        row["image_ages_ms_list"] = ";".join(f2(value / 1000.0) for value in run["image_ages_us"])
        row["pinned_delivered"] = ";".join(map(str, run["pinned_delivered"]))
        row["pinned_outside_delivered"] = ";".join(map(str, run["pinned_outside_delivered"]))
        for field, out in [("newest_age_us", "newest_age_ms"), ("oldest_image_age_us", "oldest_image_age_ms"), ("oldest_underlying_frame_age_us", "oldest_underlying_frame_age_ms"), ("dispatch_us", "dispatch_ms"), ("assembly_serialization_us", "assembly_serialization_ms")]:
            row[out] = f3(run[field] / 1000.0)
        rows.append(row)
    return rows


def render_tables(raw, summary):
    meta = raw["meta"]
    costs = {item["encoding"]: item for item in meta["candidate_costs"]}
    by_key = {(row["encoding"], row["family"], row["case"]): row for row in summary}
    lines = ["# Generated budget-modes tables (from raw_budget_modes.json; do not edit by hand)", ""]
    lines.append(f"Scene: {meta['scene']}; K={meta['requested_images']}; {meta['warmups_per_config']} warmup + {meta['repeats']} measured fresh-Host runs per condition; {len(summary)} conditions, {len(raw['runs'])} measured runs. All bytes are exact req.body UTF-8 bytes; age values are P50 over repeats unless marked max.")
    lines.append("")
    lines.append("## Table B0. Frozen candidate costs (oldest first; candidate indices 0..7)")
    lines.append("")
    lines.append("| encoding | image w x h | data URL bytes (per candidate) | total bytes | visual tokens (per candidate, Host deepseek estimate) | total tokens |")
    lines.append("|---|---|---|---:|---|---:|")
    for enc in ENC:
        c = costs[enc]
        lines.append(f"| {enc} | {c['image_width']} x {c['image_height']} | " + ", ".join(str(v) for v in c["data_url_bytes"]) + f" | {c['total_data_url_bytes']} | " + ", ".join(str(v) for v in c["visual_tokens"]) + f" | {c['total_visual_tokens']} |")
    lines.append("")
    lines.append("## Table B1. Trigger max_bytes thresholds cutting unpinned K=8 to the last m candidates")
    lines.append("")
    lines.append("| encoding | m | max_bytes limit | delivered candidates | delivered | dropped | req.body bytes | image URL bytes | round_input_tokens | degraded |")
    lines.append("|---|---:|---:|---|---:|---:|---:|---:|---:|---|")
    for enc in ENC:
        for m in [4, 2, 1]:
            r = by_key[(enc, "max_bytes", f"m{m}")]
            lines.append(f"| {enc} | {m} | {r['trigger_max_bytes']} | {r['delivered_candidates']} | {r['image_count']}/{r['requested_images']} | {r['dropped_count']} | {r['body_bytes_observed']} | {r['image_url_bytes']} | {r['round_input_tokens']} | {r['degraded_reason']} |")
    lines.append("")
    lines.append("## Table B2. Trigger max_tokens thresholds cutting unpinned K=8 to the last m candidates")
    lines.append("")
    lines.append("| encoding | m | max_tokens limit | visual tokens per image | delivered candidates | delivered | dropped | req.body bytes | round_input_tokens | degraded |")
    lines.append("|---|---:|---:|---:|---|---:|---:|---:|---:|---|")
    for enc in ENC:
        for m in [4, 2, 1]:
            r = by_key[(enc, "max_tokens", f"m{m}")]
            tokens = costs[enc]["visual_tokens"]
            per_image = sorted(set(tokens))[0] if len(set(tokens)) == 1 else "varies"
            lines.append(f"| {enc} | {m} | {r['trigger_max_tokens']} | {per_image} | {r['delivered_candidates']} | {r['image_count']}/{r['requested_images']} | {r['dropped_count']} | {r['body_bytes_observed']} | {r['round_input_tokens']} | {r['degraded_reason']} |")
    lines.append("")
    lines.append("## Table B3. pinned=true with Trigger max_images=2 (K=8)")
    lines.append("")
    lines.append("| encoding | case | pinned candidates | delivered candidates | image_count | dropped | req.body bytes | newest age P50 ms | oldest anchor age P50 ms | oldest underlying frame age P50 ms | pinned outside delivered | degraded |")
    lines.append("|---|---|---|---|---:|---:|---:|---:|---:|---:|---|---|")
    for enc in ENC:
        for case in ["unpinned_control", "pin_oldest1", "pin_oldest2", "pin_newest1", "pin_oldest3_over"]:
            r = by_key[(enc, "pinned", case)]
            lines.append(f"| {enc} | {case} | {r['pinned_candidates'] or '-'} | {r['delivered_candidates']} | {r['image_count']} | {r['dropped_count']} | {r['body_bytes_observed']} | {r['newest_age_ms_p50']} | {r['oldest_image_age_ms_p50']} | {r['oldest_underlying_frame_age_ms_p50']} | {r['pinned_outside_delivered'] or '-'} | {r['degraded_reason']} |")
    lines.append("")
    lines.append("## Table B4. Simultaneous budgets and cross-level min() (K=8, all unpinned)")
    lines.append("")
    lines.append("| encoding | case | trigger max_images | trigger max_bytes | trigger max_tokens | host max_bytes | host max_tokens | delivered candidates | delivered | dropped | req.body bytes | round_input_tokens | degraded |")
    lines.append("|---|---|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---|")
    for enc in ENC:
        for case in ["img4_bytes2_tokens4", "img6_bytes4_tokens4", "img1_bytes4_tokens4", "trigger_img4_host_bytes2", "trigger_img4_host_tokens2"]:
            r = by_key[(enc, "combo", case)]
            fmtv = lambda value: "-" if value is None else str(value)
            lines.append(f"| {enc} | {case} | {fmtv(r['trigger_max_images'])} | {fmtv(r['trigger_max_bytes'])} | {fmtv(r['trigger_max_tokens'])} | {fmtv(r['host_max_bytes'])} | {fmtv(r['host_max_tokens'])} | {r['delivered_candidates']} | {r['image_count']}/{r['requested_images']} | {r['dropped_count']} | {r['body_bytes_observed']} | {r['round_input_tokens']} | {r['degraded_reason']} |")
    lines.append("")
    lines.append("## Table B5. Per-delivered-image age P50 ms (max ms) for the pinned and combo cases")
    lines.append("")
    lines.append("| encoding | family | case | delivered candidates | image ages P50 ms by delivered position (max ms) |")
    lines.append("|---|---|---|---|---|")
    for enc in ENC:
        for family in ["pinned", "combo"]:
            for row in summary:
                if row["encoding"] != enc or row["family"] != family:
                    continue
                p50s = row["image_age_ms_p50_list"].split(";") if row["image_age_ms_p50_list"] else []
                maxs = row["image_age_ms_max_list"].split(";") if row["image_age_ms_max_list"] else []
                ages = ", ".join(f"{p50} ({mx})" for p50, mx in zip(p50s, maxs))
                lines.append(f"| {enc} | {family} | {row['case']} | {row['delivered_candidates']} | {ages} |")
    lines.append("")
    return "\n".join(lines).rstrip("\n") + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--raw", required=True, help="raw_budget_modes.json written by bench_dynamic_media_budget")
    parser.add_argument("--out-dir", required=True)
    args = parser.parse_args()
    raw = json.loads(Path(args.raw).read_text(encoding="utf-8"))
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    summary, checks = build_summary(raw)
    runs = run_rows(raw)
    write_csv(out / "summary_budget_modes.csv", list(summary[0].keys()), summary)
    write_csv(out / "summary_budget_modes_runs.csv", list(runs[0].keys()), runs)
    (out / "report_tables_budget_modes.md").write_text(render_tables(raw, summary), encoding="utf-8")
    mismatches = [row["condition_id"] for row in summary if not row["expected_matches_all"]]
    over = [(row["condition_id"], row["actual_over_budget_which"]) for row in summary if row["actual_over_budget_which"]]
    print("conditions", len(summary), "runs", len(runs), "->", out)
    print("threshold checks", checks["threshold_checks"], "bad", len(checks["threshold_bad"]), "candidate meta checks", checks["candidate_meta_checked"])
    print("expected mismatches", mismatches)
    print("actual over-budget conditions", over)


if __name__ == "__main__":
    main()
