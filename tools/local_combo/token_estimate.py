#!/usr/bin/env python3
"""Offline token-scale estimate: local structured OCR/ASR outputs vs pure-cloud VLM input.

NO paid API, cloud endpoint or model is called, and no credentials are read or
required.  Every cloud latency/success/billing field is NOT TESTED.  Only token
arithmetic is done, using the repository's existing budget estimate formula
(docs/BUDGET.md sections 2.1-2.2 and the deepseek-flash preset values in
section 3), plus the simpler chars/4 cross-check requested in the task.

Inputs:
  * tools/local_combo/evidence/co-residency-2026-12-29.json
      actual measured local OCR structured payloads and ASR final transcripts
  * tools/local_combo/evidence/upstream-encoding-raw-glyph-n8.json
      read-only snapshot of two upstream media-bench encoding rows (raw/glyph,
      N=8, 1280x720) used to size the visual input a pure-cloud VLM would need
  * docs/BUDGET.md
      formulas: text_tokens = ceil(ascii_bytes/3.5 + wide_chars/1.0) (and
      structural per_request 4, per_item 4, per_block 2); image_tokens =
      min(cap, ceil(effective_area * cap / max_area)) with low = low_edge^2,
      high = clamp(width*height, min_area, max_area); low_edge 512,
      min_area 295936, max_area 1690000, cap 1024.

Run: python tools/local_combo/token_estimate.py
"""
from __future__ import annotations

import argparse
import csv
import json
import math
import os
import sys
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
EVIDENCE_DIR = REPO_ROOT / "tools" / "local_combo" / "evidence"
DEFAULT_TAG = "2026-12-29"

# docs/BUDGET.md section 3 "deepseek-flash" preset (same text coefficients for minimax-m4).
PRESET = {
    "name": "deepseek-flash preset from docs/BUDGET.md section 3",
    "text": {"ascii_bytes_per_token": 3.5, "wide_chars_per_token": 1.0,
             "per_request": 4, "per_item": 4, "per_block": 2, "per_tool": 2},
    "image": {"low_edge": 512, "min_area": 295936, "max_area": 1690000, "cap": 1024},
}

# Representative prompt placeholders.  They are assumptions, not provider-measured prompts;
# changing the wording only moves the small text-token term (a few tokens).
OCR_PROMPT = "Read all visible text in this screenshot and return each line with its bounding box and confidence as JSON."
DYNAMIC_PROMPT = "These images show recent frames from a changing UI. Report the current visible state and the observed changes as JSON."


def text_tokens(s: str) -> int:
    """docs/BUDGET.md 2.1: ceil(ascii_bytes/3.5 + wide_chars/1.0); structural overhead excluded."""
    if not s:
        return 0
    ascii_bytes = sum(1 for ch in s if ord(ch) < 128)
    wide_chars = len(s) - ascii_bytes
    value = ascii_bytes / PRESET["text"]["ascii_bytes_per_token"] + wide_chars / PRESET["text"]["wide_chars_per_token"]
    return int(math.ceil(value - 1e-9))


def chars_over_4(s: str) -> int:
    return int(math.ceil(len(s) / 4.0))


def image_tokens(width: int, height: int, detail: str) -> int:
    """docs/BUDGET.md 2.2 for the deepseek-flash image rule."""
    img = PRESET["image"]
    if detail == "low":
        effective_area = img["low_edge"] ** 2
    elif detail == "high":
        effective_area = min(max(width * height, img["min_area"]), img["max_area"])
    else:
        raise ValueError("detail must be low or high")
    value = effective_area * img["cap"] / img["max_area"]
    return int(min(img["cap"], math.ceil(value - 1e-9)))


def value_counts(values: list[float]) -> dict[str, int]:
    """Exact per-value frequencies (JSON object keys are strings)."""
    counts: dict[str, int] = {}
    for value in values:
        key = str(int(value)) if isinstance(value, (int, float)) and float(value).is_integer() else str(value)
        counts[key] = counts.get(key, 0) + 1
    return dict(sorted(counts.items(), key=lambda kv: float(kv[0])))


def summarize(values: list[float]) -> dict[str, Any]:
    if not values:
        return {"n": 0, "min": None, "mean": None, "p50": None, "p95": None, "p99": None, "max": None}
    ordered = sorted(values)
    def pct(q: float) -> float:
        index = min(len(ordered) - 1, max(0, math.ceil(q * len(ordered)) - 1))
        return ordered[index]
    return {"n": len(ordered), "min": round(ordered[0], 3), "mean": round(sum(ordered) / len(ordered), 3),
            "p50": round(pct(0.50), 3), "p95": round(pct(0.95), 3), "p99": round(pct(0.99), 3),
            "max": round(ordered[-1], 3)}


def formula_checks() -> list[dict[str, Any]]:
    checks = []
    for (w, h, detail, expected) in [(1024, 1024, "high", 636), (512, 512, "low", 159), (512, 512, "high", 180), (2000, 2000, "high", 1024)]:
        got = image_tokens(w, h, detail)
        checks.append({"formula": f"image_tokens({w},{h},{detail})", "expected_from_docs": expected, "got": got, "pass": got == expected})
    got = text_tokens("x" * 207)
    checks.append({"formula": "text_tokens(207 ascii bytes)", "expected_from_docs": 60, "got": got, "pass": got == 60})
    if not all(c["pass"] for c in checks):
        raise AssertionError("formula self-check failed: " + json.dumps(checks))
    return checks


def envelope_text_item() -> int:
    t = PRESET["text"]
    return t["per_request"] + t["per_item"] + t["per_block"]


def envelope_text_and_image_item() -> int:
    t = PRESET["text"]
    return t["per_request"] + t["per_item"] + 2 * t["per_block"]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--run-evidence", default=str(EVIDENCE_DIR / f"co-residency-{DEFAULT_TAG}.json"))
    ap.add_argument("--upstream-snapshot", default=str(EVIDENCE_DIR / "upstream-encoding-raw-glyph-n8.json"))
    ap.add_argument("--out-dir", default=str(EVIDENCE_DIR))
    ap.add_argument("--tag", default=DEFAULT_TAG)
    args = ap.parse_args()
    run = json.load(open(args.run_evidence, encoding="utf-8-sig"))
    upstream = json.load(open(args.upstream_snapshot, encoding="utf-8-sig"))
    requests = [r for r in run["requests"] if r.get("phase") in ("alt", "conc") and r.get("success")]
    ocr_rows = [r for r in requests if r.get("worker") == "ocr"]
    asr_rows = [r for r in requests if r.get("worker") == "asr"]
    if not ocr_rows or not asr_rows:
        raise SystemExit("measured OCR and ASR requests are required for token estimate")

    local_rows: list[dict[str, Any]] = []
    ocr_agg: dict[str, list[float]] = {k: [] for k in ["payload_chars", "payload_utf8_bytes", "payload_text_tokens",
                                                      "payload_chars_over_4", "regions_json_text_tokens",
                                                      "regions_json_chars_over_4", "readable_text_tokens",
                                                      "readable_text_chars_over_4"]}
    for r in ocr_rows:
        resp = r["response"]
        payload = {
            "kind": "ocr.result", "operator": "local_ocr.easyocr",
            "generation": resp.get("generation"), "expires_at_ms": resp.get("expires_at_ms"),
            "width": resp.get("width"), "height": resp.get("height"),
            "regions": resp.get("regions", []),
        }
        payload_json = json.dumps(payload, ensure_ascii=False, separators=(",", ":"))
        regions_json = json.dumps(resp.get("regions", []), ensure_ascii=False, separators=(",", ":"))
        readable = "\n".join(str(reg.get("text", "")) for reg in resp.get("regions", []))
        vals = {
            "payload_chars": len(payload_json), "payload_utf8_bytes": len(payload_json.encode("utf-8")),
            "payload_text_tokens": text_tokens(payload_json), "payload_chars_over_4": chars_over_4(payload_json),
            "regions_json_text_tokens": text_tokens(regions_json), "regions_json_chars_over_4": chars_over_4(regions_json),
            "readable_text_tokens": text_tokens(readable), "readable_text_chars_over_4": chars_over_4(readable),
        }
        for k, v in vals.items():
            ocr_agg[k].append(float(v))
        local_rows.append({"worker": "ocr", "request_id": r["request_id"], "phase": r["phase"], "round": r["round"],
                           **{k: vals[k] for k in ("payload_chars", "payload_utf8_bytes", "payload_text_tokens", "payload_chars_over_4")},
                           "structured_json_text_tokens": vals["regions_json_text_tokens"],
                           "plain_text": readable})
    asr_agg: dict[str, list[float]] = {k: [] for k in ["final_text_chars", "final_text_utf8_bytes", "final_text_tokens",
                                                       "final_text_chars_over_4", "finals_json_text_tokens", "finals_json_chars_over_4"]}
    for r in asr_rows:
        resp = r["response"]
        finals = resp.get("finals", [])
        plain = " ".join(str(f.get("text", "")) for f in finals).strip()
        finals_json = json.dumps(finals, ensure_ascii=False, separators=(",", ":"))
        vals = {
            "final_text_chars": len(plain), "final_text_utf8_bytes": len(plain.encode("utf-8")),
            "final_text_tokens": text_tokens(plain), "final_text_chars_over_4": chars_over_4(plain),
            "finals_json_text_tokens": text_tokens(finals_json), "finals_json_chars_over_4": chars_over_4(finals_json),
        }
        for k, v in vals.items():
            asr_agg[k].append(float(v))
        local_rows.append({"worker": "asr", "request_id": r["request_id"], "phase": r["phase"], "round": r["round"],
                           "payload_chars": vals["final_text_chars"], "payload_utf8_bytes": vals["final_text_utf8_bytes"],
                           "payload_text_tokens": vals["final_text_tokens"], "payload_chars_over_4": vals["final_text_chars_over_4"],
                           "structured_json_text_tokens": vals["finals_json_text_tokens"], "plain_text": plain})
    ocr_summary = {k: summarize(v) for k, v in ocr_agg.items()}
    asr_summary = {k: summarize(v) for k, v in asr_agg.items()}

    ocr_payload_tokens_median = ocr_summary["payload_text_tokens"]["p50"]
    asr_text_tokens_median = asr_summary["final_text_tokens"]["p50"]
    asr_finals_json_tokens_median = asr_summary["finals_json_text_tokens"]["p50"]
    local_text_overhead = envelope_text_item()
    cloud_overhead = envelope_text_and_image_item()
    ocr_prompt_tokens = text_tokens(OCR_PROMPT)
    dynamic_prompt_tokens = text_tokens(DYNAMIC_PROMPT)

    def scenario(scenario_id: str, local_tokens_median: float, local_tokens_chars4_median: float,
                 prompt: str, prompt_tokens: int, width: int, height: int, evidence_kind: str,
                 extra: dict[str, Any] | None = None) -> dict[str, Any]:
        low_img = image_tokens(width, height, "low")
        high_img = image_tokens(width, height, "high")
        local_total = local_tokens_median + local_text_overhead
        cloud_content_low = prompt_tokens + low_img
        cloud_content_high = prompt_tokens + high_img
        cloud_total_low = cloud_content_low + cloud_overhead
        cloud_total_high = cloud_content_high + cloud_overhead
        out = {
            "id": scenario_id,
            "local_measured": {
                "evidence": evidence_kind,
                "tokens_repo_formula_median": local_tokens_median,
                "tokens_chars_over_4_median": local_tokens_chars4_median,
                "envelope_text_item_overhead_tokens": local_text_overhead,
                "with_text_item_envelope": local_total,
            },
            "pure_cloud_vlm_estimate": {
                "status": "ESTIMATE ONLY — NOT TESTED (no cloud API/model call, no credentials, no billing data)",
                "image_width": width, "image_height": height,
                "images_per_request": 1,
                "image_tokens_low_detail": low_img, "image_tokens_high_detail": high_img,
                "prompt_text_tokens": prompt_tokens,
                "prompt": prompt,
                "text_plus_image_item_envelope_tokens": cloud_overhead,
                "input_tokens_low_detail": cloud_total_low,
                "input_tokens_high_detail": cloud_total_high,
                "content_tokens_excluding_envelope_high": cloud_content_high,
            },
            "estimate_ratio": {
                "local_over_cloud_high": round(local_total / cloud_total_high, 3),
                "estimated_input_token_reduction_pct_vs_cloud_high": round((1.0 - local_total / cloud_total_high) * 100.0, 1),
                "estimated_input_token_reduction_pct_vs_cloud_low": round((1.0 - local_total / cloud_total_low) * 100.0, 1),
                "note": "ratio of per-request input text tokens only; not latency, throughput, accuracy or price",
            },
        }
        if extra:
            out.update(extra)
        return out

    enc_rows = {row["encoding"]: row for row in upstream.get("rows", [])}
    scenarios = []
    scenarios.append(scenario(
        "ocr_static_960x540", ocr_payload_tokens_median, ocr_summary["payload_chars_over_4"]["p50"],
        OCR_PROMPT, ocr_prompt_tokens, 960, 540,
        "measured local EasyOCR structured ocr.result payload from the 50 measured co-residency requests (median)",
        {"note": "pure-cloud alternative directly sends the same 960x540 synthetic UI screenshot + prompt; no cloud call made"},
    ))
    for enc in ("raw", "glyph"):
        if enc not in enc_rows:
            continue
        row = enc_rows[enc]
        scenarios.append(scenario(
            f"dynamic_screen_{enc}_n8_1280x720", ocr_payload_tokens_median, ocr_summary["payload_chars_over_4"]["p50"],
            DYNAMIC_PROMPT, dynamic_prompt_tokens, int(upstream["encoded_width"]), int(upstream["encoded_height"]),
            "proxy: measured local OCR structured payload median (960x540 fixture); not OCR on media-bench's 1280x720 frames",
            {
                "note": "media-bench snapshot row: one encoded image per request at 1280x720 JPEG q90 (N=8 window). Image token count depends on dimensions/detail only, not on encoded bytes, so image_part_json_bytes is context for transport not tokens. Annotation text excluded from tokens.",
                "upstream_media_bench_snapshot_row": row,
                "upstream_encoding_only_p50_ms_local": row.get("total_p50_ms"),
                "upstream_ocr_strict_recall_mean": row.get("ocr_strict_recall_mean"),
            },
        ))
    asr_scenario = {
        "id": "asr_transcript_from_audio",
        "local_measured": {
            "evidence": "measured local faster-whisper tiny final transcript text from 50 measured co-residency requests (median)",
            "tokens_repo_formula_median": asr_text_tokens_median,
            "tokens_chars_over_4_median": asr_summary["final_text_chars_over_4"]["p50"],
            "finals_json_structured_tokens_median": asr_finals_json_tokens_median,
            "final_text_example": asr_rows[0]["final_text"] if asr_rows else None,
            "envelope_text_item_overhead_tokens": local_text_overhead,
            "with_text_item_envelope": asr_text_tokens_median + local_text_overhead,
        },
        "pure_cloud_vlm_estimate": {
            "status": "NOT APPLICABLE for an image-only VLM; NOT TESTED / NOT ESTIMATED for a cloud audio-capable model",
            "image_route": "An image-only VLM cannot receive or transcribe the WAV. docs/BUDGET.md defines only text and image token rules; no audio token rule exists in this repository.",
            "audio_route": "A cloud audio-capable model's audio token scale is provider-specific and was not estimated or tested here (no paid API, no credentials).",
            "note": "If a pure-cloud VLM watches the screen as video frames instead, its image-token cost per request is the dynamic_screen_* rows above; that visual route does not by itself transcribe the spoken WAV.",
        },
        "estimate_ratio": None,
    }
    scenarios.append(asr_scenario)

    out = {
        "evidence": "local_combo_token_scale_estimate",
        "schema": "hyperreactor.local_combo.token_estimate/1",
        "generated_at_utc": run.get("generated_at_utc"),
        "cloud_api_called": False,
        "paid_api_called": False,
        "api_keys_used": False,
        "cloud_latency": "NOT TESTED",
        "cloud_success_rate": "NOT TESTED",
        "cloud_billing": "NOT TESTED",
        "method": {
            "repo_formula_source": "docs/BUDGET.md sections 2.1 (text), 2.2 (image), 2.3 structural overhead, 3 (preset values)",
            "text_formula": "text_tokens(s) = ceil(ascii_bytes(s)/3.5 + wide_chars(s)/1.0); empty string = 0",
            "image_formula": "image_tokens = min(cap, ceil(effective_area * cap / max_area)); low: effective_area = low_edge^2; high: effective_area = clamp(w*h, min_area, max_area)",
            "preset": PRESET,
            "chars_over_4": "ceil(len(s)/4) on Unicode code points; crude cross-check, underestimates CJK relative to repo formula",
            "envelope": "repo formula: per_request 4 + per_item 4 + per_block 2; a single user item with prompt text block + image block = 4+4+2+2 = 12; local text-only single item = 4+4+2 = 10",
            "prompt_assumption": "fixed representative prompts are assumptions; actual prompt wording would move text tokens by a few tokens only",
            "chat_history_tools_output_tokens": "excluded from both sides; only one request's input content is compared",
            "image_annotations": "excluded (not counted in image tokens; media-bench byte-accounting note not converted to tokens)",
        },
        "formula_checks": formula_checks(),
        "local_measured": {
            "requests_used": {"ocr": len(ocr_rows), "asr": len(asr_rows), "excluded_warmup": len(run.get("warmups", []))},
            "ocr_structured_payload": {
                "description": "compact JSON of sanitized ocr.result signal payload (kind/operator/generation/expires_at_ms/width/height/regions with text, bbox, confidence)",
                "summary": ocr_summary,
                "value_counts": {k: value_counts(ocr_agg[k]) for k in ("payload_chars", "payload_utf8_bytes", "payload_text_tokens", "payload_chars_over_4")},
                "note": "Token counts are identical across all 50 OCR requests; chars/bytes vary slightly with generation/expires_at_ms digit width. Use medians for size and the all-identical token count; do not call every payload byte-identical.",
            },
            "asr_final_transcript": {
                "description": "space-joined final transcript text; plus the finals JSON array as structured cross-check",
                "summary": asr_summary,
                "value_counts": {k: value_counts(asr_agg[k]) for k in ("final_text_chars", "final_text_utf8_bytes", "final_text_tokens", "final_text_chars_over_4")},
            },
            "representative_ocr_payload_example_chars": local_rows[0]["payload_chars"] if local_rows else None,
            "representative_asr_text": asr_rows[0]["final_text"] if asr_rows else None,
        },
        "upstream_encoding_snapshot": {
            "snapshot_file": Path(args.upstream_snapshot).name,
            "note": upstream.get("note"),
            "source_file_sha256": upstream.get("source_file_sha256"),
            "rows_used": [r.get("encoding") for r in upstream.get("rows", [])],
        },
        "scenarios": scenarios,
        "caveats": [
            "Cloud figures are offline token-scale ESTIMATES only. No paid API, endpoint, credential or network call was used; cloud latency, success rate, accuracy, throughput and billing are NOT TESTED.",
            "Local token counts are computed from actual measured local outputs (structured JSON payloads and final transcripts). Actual provider tokenizers/scaling may differ from the repo planning formula; calibrate against provider usage replies before quoting cost.",
            "The dynamic-screen local-side token proxy uses the measured 960x540 OCR payload, not OCR run on media-bench's 1280x720 frames; upstream media-bench rows anchor only the cloud-side image dimensions and context.",
            "Per-request comparison covers one request's input tokens; it excludes output tokens, tool definitions, conversation history, annotations, retries and cache discounts.",
            "The ASR row has no image-only VLM equivalent: audio transcription requires an audio-capable model and its token rule is not in this repository's budget formula.",
        ],
    }
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    json_path = out_dir / f"token-estimate-{args.tag}.json"
    json_path.write_text(json.dumps(out, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    csv_path = out_dir / f"token-estimate-{args.tag}.csv"
    with open(csv_path, "w", newline="", encoding="utf-8") as fh:
        fields = ["worker", "request_id", "phase", "round", "payload_chars", "payload_utf8_bytes",
                  "payload_text_tokens", "payload_chars_over_4", "structured_json_text_tokens", "plain_text"]
        writer = csv.DictWriter(fh, fieldnames=fields, extrasaction="ignore")
        writer.writeheader()
        writer.writerows(local_rows)
    def out_label(path: Path) -> str:
        try:
            return str(path.resolve().relative_to(REPO_ROOT.resolve()))
        except ValueError:
            return str(path)

    print(json.dumps({
        "ok": True,
        "token_estimate": out_label(json_path),
        "csv": out_label(csv_path),
        "local_medians": {
            "ocr_payload_repo_tokens": ocr_summary["payload_text_tokens"]["p50"],
            "ocr_payload_chars_over_4": ocr_summary["payload_chars_over_4"]["p50"],
            "asr_final_text_repo_tokens": asr_summary["final_text_tokens"]["p50"],
            "asr_final_text_chars_over_4": asr_summary["final_text_chars_over_4"]["p50"],
            "asr_finals_json_repo_tokens": asr_summary["finals_json_text_tokens"]["p50"],
        },
        "cloud_estimates": [
            {"id": s["id"], "cloud_high": s["pure_cloud_vlm_estimate"].get("input_tokens_high_detail"),
             "cloud_low": s["pure_cloud_vlm_estimate"].get("input_tokens_low_detail"),
             "ratio": (s.get("estimate_ratio") or {}).get("local_over_cloud_high") if s.get("estimate_ratio") else None}
            for s in scenarios
        ],
    }, ensure_ascii=False, indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
