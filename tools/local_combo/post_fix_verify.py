#!/usr/bin/env python3
"""Post-fix verification: fixed upstream serve-jsonl vs additive driver vs pre-fix counterexample.

The branch now contains local-audio-stream 178e43d9: unmodified
`python -m local_audio serve-jsonl` keeps one loaded FasterWhisperBackend and
builds a fresh VAD/pipeline/queue/bridge/host mirror per transcribe.  This
script launches the real fixed CLI (same audio venv, real CUDA tiny model) with
two consecutive transcribe ops plus a stats/shutdown op, then launches
asr_resident_driver.py in the same way, and compares both against the committed
pre-fix counterexample (upstream-serve-jsonl-two-transcribes-2026-12-29.json).

It is read-only with respect to the workers and writes only sanitized evidence:
  tools/local_combo/evidence/serve-jsonl-fixed-verification-<tag>.json
No network/cloud call, no paid API, no credential.
"""
from __future__ import annotations

import argparse
import json
import platform
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from combo_bench import (  # noqa: E402
    ASR_EXPECTED,
    AUDIO_DIR,
    Config,
    DEFAULT_OUT_DIR,
    DEFAULT_TAG,
    REPO_ROOT,
    add_common_args,
    normalize_speech,
    utc_now,
)


def git_info() -> dict[str, Any]:
    info: dict[str, Any] = {}
    try:
        info["head"] = subprocess.check_output(["git", "-C", str(REPO_ROOT), "rev-parse", "HEAD"], text=True, timeout=10).strip()
        info["branch"] = subprocess.check_output(["git", "-C", str(REPO_ROOT), "rev-parse", "--abbrev-ref", "HEAD"], text=True, timeout=10).strip()
        info["subject"] = subprocess.check_output(["git", "-C", str(REPO_ROOT), "log", "-1", "--format=%s"], text=True, timeout=10).strip()
        ancestor = subprocess.run(["git", "-C", str(REPO_ROOT), "merge-base", "--is-ancestor", "178e43d9", "HEAD"], timeout=10)
        info["fix_commit_178e43d9_is_ancestor_of_head"] = ancestor.returncode == 0
    except Exception as error:
        info["git_error"] = type(error).__name__ + ": " + str(error)[:200]
    return info


def analysis(responses: list[dict[str, Any]], expected_exit: int | None = None, exit_code: int | None = None) -> dict[str, Any]:
    events = [r.get("event") for r in responses if isinstance(r, dict)]
    trans = [r for r in responses if isinstance(r, dict) and r.get("event") == "transcribe_result"]
    errors = [r for r in responses if isinstance(r, dict) and r.get("event") == "error"]
    stats_msgs = []
    for r in responses:
        if isinstance(r, dict) and isinstance(r.get("stats"), dict):
            stats_msgs.append((r.get("event"), r["stats"]))
    pids: list[int] = []
    load_ms_values: list[float] = []
    final_counts_all: list[Any] = []
    delta_load: list[Any] = []
    delta_peak: list[Any] = []
    for _event, st in stats_msgs:
        proc = st.get("process") if isinstance(st.get("process"), dict) else {}
        if proc.get("pid") is not None:
            pids.append(int(proc["pid"]))
        if st.get("load_ms") is not None:
            load_ms_values.append(float(st["load_ms"]))
        lat = st.get("latency_ms") if isinstance(st.get("latency_ms"), dict) else {}
        fin = lat.get("final") if isinstance(lat.get("final"), dict) else {}
        final_counts_all.append(fin.get("count"))
        vram = st.get("vram") if isinstance(st.get("vram"), dict) else {}
        if vram.get("delta_load_mib") is not None:
            delta_load.append(vram.get("delta_load_mib"))
        if vram.get("delta_peak_observed_mib") is not None:
            delta_peak.append(vram.get("delta_peak_observed_mib"))
    final_counts_after_transcribe: list[Any] = []
    for r in trans:
        st = r.get("stats") if isinstance(r.get("stats"), dict) else {}
        lat = st.get("latency_ms") if isinstance(st.get("latency_ms"), dict) else {}
        fin = lat.get("final") if isinstance(lat.get("final"), dict) else {}
        final_counts_after_transcribe.append(fin.get("count"))
    finals_payloads = [r.get("finals") for r in trans]
    final_texts = [[str(f.get("text", "")) for f in (r.get("finals") or []) if isinstance(f, dict)] for r in trans]
    success_list = [len(texts) >= 1 and normalize_speech(" ".join(texts)) == normalize_speech(ASR_EXPECTED) for texts in final_texts]
    driver_marker = any(
        isinstance(r, dict) and (r.get("driver") is not None)
        or (isinstance(r, dict) and isinstance(r.get("stats"), dict) and r["stats"].get("driver") is not None)
        for r in responses
    )
    return {
        "events": events,
        "exit_code": exit_code,
        "expected_exit_code": expected_exit,
        "transcribe_result_count": len(trans),
        "error_codes": [r.get("code") for r in errors],
        "errors": [{"code": r.get("code"), "message": r.get("message"), "details": r.get("details")} for r in errors],
        "final_texts": final_texts,
        "expected_final_text": ASR_EXPECTED,
        "transcribe_success_each": success_list,
        "all_transcribes_expected": bool(trans) and all(success_list),
        "event_counts": [r.get("event_counts") for r in trans],
        "wall_ms_each": [r.get("wall_ms") for r in trans],
        "finals_payloads": finals_payloads,
        "acks": [r.get("acks") for r in trans],
        "stats_message_events": [ev for ev, _st in stats_msgs],
        "pids_across_stats_messages": pids,
        "unique_pids": sorted(set(pids)),
        "same_pid_across_all_stats_messages": len(pids) > 0 and len(set(pids)) == 1,
        "load_ms_values_across_stats_messages": load_ms_values,
        "unique_load_ms_values": sorted(set(load_ms_values)),
        "same_load_ms_across_all_stats_messages": len(load_ms_values) > 0 and len(set(load_ms_values)) == 1,
        "final_decode_count_after_each_transcribe": final_counts_after_transcribe,
        "final_decode_count_sequence_all_stats": final_counts_all,
        "delta_load_mib_values": delta_load,
        "delta_peak_observed_mib_values": delta_peak,
        "driver_marker_present": bool(driver_marker),
    }


def run_session(cfg: Config, argv: list[str], cwd: Path, timeout_s: float) -> dict[str, Any]:
    lines = [
        {"op": "transcribe", "wav": str(cfg.wav), "pace": False},
        {"op": "transcribe", "wav": str(cfg.wav), "pace": False},
        {"op": "stats"},
        {"op": "shutdown"},
    ]
    payload = "".join(json.dumps(x, ensure_ascii=False) + "\n" for x in lines)
    started_utc = utc_now()
    started = time.perf_counter()
    timed_out = False
    stdout = stderr = ""
    exit_code: int | None = None
    try:
        proc = subprocess.run(
            argv, cwd=str(cwd), env=cfg.child_env(), input=payload,
            capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout_s,
        )
        stdout, stderr, exit_code = proc.stdout, proc.stderr, proc.returncode
    except subprocess.TimeoutExpired as error:
        timed_out = True
        stdout = error.stdout if isinstance(error.stdout, str) else (error.stdout or b"").decode("utf-8", "replace") if error.stdout else ""
        stderr = error.stderr if isinstance(error.stderr, str) else (error.stderr or b"").decode("utf-8", "replace") if error.stderr else ""
    elapsed_ms = round((time.perf_counter() - started) * 1000.0, 1)
    responses: list[Any] = []
    nonjson: list[str] = []
    for line in (stdout or "").splitlines():
        if not line.strip():
            continue
        try:
            responses.append(json.loads(line))
        except json.JSONDecodeError:
            nonjson.append(line.strip()[:1000])
    return {
        "argv_display": cfg.argv_display(argv),
        "cwd_display": cfg.scrub(str(cwd)),
        "requests_sent": lines,
        "started_utc": started_utc,
        "elapsed_ms": elapsed_ms,
        "timed_out": timed_out,
        "exit_code": exit_code,
        "non_json_stdout": nonjson,
        "stderr_tail": (stderr or "").splitlines()[-30:],
        "responses": responses,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    add_common_args(ap)
    ap.add_argument("--old-evidence", default=str(DEFAULT_OUT_DIR / f"upstream-serve-jsonl-two-transcribes-{DEFAULT_TAG}.json"))
    ap.add_argument("--timeout-s", type=float, default=240.0)
    args = ap.parse_args()
    cfg = Config(args)

    fixed_argv = cfg.asr_upstream_argv(cfg.asr_budget_mib)
    fixed = run_session(cfg, fixed_argv, AUDIO_DIR, args.timeout_s)
    fixed_analysis = analysis(fixed["responses"], expected_exit=0, exit_code=fixed["exit_code"])

    driver_argv = cfg.asr_driver_argv(cfg.asr_budget_mib)
    driver = run_session(cfg, driver_argv, AUDIO_DIR, args.timeout_s)
    driver_analysis = analysis(driver["responses"], expected_exit=0, exit_code=driver["exit_code"])

    old_path = Path(args.old_evidence)
    old = json.load(open(old_path, encoding="utf-8-sig")) if old_path.exists() else {}
    old_responses = old.get("stdout_responses") if isinstance(old.get("stdout_responses"), list) else []
    old_analysis = analysis(old_responses, expected_exit=0, exit_code=old.get("exit_code"))
    old_compare = {
        "file": cfg.scrub(str(old_path)),
        "exit_code": old.get("exit_code"),
        "events": old_analysis["events"],
        "first_transcribe_succeeded": old_analysis["transcribe_result_count"] >= 1 and all(old_analysis["transcribe_success_each"]),
        "transcribe_result_count": old_analysis["transcribe_result_count"],
        "error_codes": old_analysis["error_codes"],
        "second_transcribe_error": "PipelineClosedError" in old_analysis["error_codes"],
        "wall_ms_each": old_analysis["wall_ms_each"],
    }

    fixed_vs_driver = {
        "same_final_texts": fixed_analysis["final_texts"] == driver_analysis["final_texts"],
        "same_finals_payloads": fixed_analysis["finals_payloads"] == driver_analysis["finals_payloads"],
        "same_event_counts": fixed_analysis["event_counts"] == driver_analysis["event_counts"],
        "same_acks": fixed_analysis["acks"] == driver_analysis["acks"],
        "same_expected_success": fixed_analysis["all_transcribes_expected"] == driver_analysis["all_transcribes_expected"],
        "note": "fixed upstream serve-jsonl response has no driver marker; driver response carries its additive marker. Final payloads/acks themselves should match.",
    }
    checks = {
        "fix_commit_is_ancestor_of_head": bool(git_info().get("fix_commit_178e43d9_is_ancestor_of_head")),
        "fixed_exit_zero": fixed["exit_code"] == 0 and not fixed["timed_out"],
        "fixed_two_consecutive_transcribe_results": fixed_analysis["transcribe_result_count"] == 2 and not fixed_analysis["error_codes"],
        "fixed_both_finals_match_expected": fixed_analysis["all_transcribes_expected"] is True,
        "fixed_same_pid_across_all_stats_messages": fixed_analysis["same_pid_across_all_stats_messages"],
        "fixed_same_load_ms_across_all_stats_messages": fixed_analysis["same_load_ms_across_all_stats_messages"],
        "fixed_cumulative_final_decode_counts_1_then_2": fixed_analysis["final_decode_count_after_each_transcribe"] == [1, 2],
        "fixed_has_no_driver_marker": fixed_analysis["driver_marker_present"] is False,
        "driver_exit_zero": driver["exit_code"] == 0 and not driver["timed_out"],
        "driver_two_consecutive_transcribe_results": driver_analysis["transcribe_result_count"] == 2 and not driver_analysis["error_codes"],
        "driver_both_finals_match_expected": driver_analysis["all_transcribes_expected"] is True,
        "driver_same_pid": driver_analysis["same_pid_across_all_stats_messages"],
        "driver_same_load_ms": driver_analysis["same_load_ms_across_all_stats_messages"],
        "driver_cumulative_final_decode_counts_1_then_2": driver_analysis["final_decode_count_after_each_transcribe"] == [1, 2],
        "fixed_vs_driver_same_finals_payloads": fixed_vs_driver["same_finals_payloads"],
        "fixed_vs_driver_same_event_counts": fixed_vs_driver["same_event_counts"],
        "fixed_vs_driver_same_expected_success": fixed_vs_driver["same_expected_success"],
        "old_prefix_first_ok_second_pipeline_closed": bool(old_compare["first_transcribe_succeeded"] and old_compare["second_transcribe_error"] and old_compare["transcribe_result_count"] == 1),
    }
    all_passed = all(checks.values())
    evidence = {
        "evidence": "post_fix_serve_jsonl_verification",
        "schema": "hyperreactor.local_combo.post_fix_verify/1",
        "generated_at_utc": utc_now(),
        "merged_fix_commit": "178e43d9",
        "fix_subject": "Fix serve-jsonl to reuse resident ASR backend across requests",
        "git": git_info(),
        "host": {"platform": platform.platform(), "python": sys.version.split()[0]},
        "config_display": cfg.display(),
        "measurement": "real audio venv, real cached faster-whisper tiny on CUDA; each session is one worker subprocess receiving two consecutive transcribe ops, a stats op and shutdown; transcriptions unpaced; no cloud/API call",
        "fixed_upstream": {**{k: v for k, v in fixed.items() if k != "responses"}, "analysis": fixed_analysis, "responses": fixed["responses"]},
        "driver": {**{k: v for k, v in driver.items() if k != "responses"}, "analysis": driver_analysis, "responses": driver["responses"]},
        "old_prefix_counterexample": old_compare,
        "fixed_vs_driver": fixed_vs_driver,
        "checks": checks,
        "all_passed": all_passed,
    }
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"serve-jsonl-fixed-verification-{cfg.tag}.json"
    cleaned = cfg.scrub_obj(evidence)
    text = json.dumps(cleaned, ensure_ascii=False, indent=1) + "\n"
    assert str(Path.home()) not in text, "home directory leaked"
    path.write_text(text, encoding="utf-8")
    print(json.dumps({
        "ok": all_passed,
        "evidence": str(path.name),
        "fixed": {"exit": fixed["exit_code"], "events": fixed_analysis["events"], "wall_ms": fixed_analysis["wall_ms_each"],
                  "pids": fixed_analysis["unique_pids"], "load_ms": fixed_analysis["unique_load_ms_values"],
                  "final_decode_counts": fixed_analysis["final_decode_count_after_each_transcribe"], "errors": fixed_analysis["error_codes"]},
        "driver": {"exit": driver["exit_code"], "events": driver_analysis["events"], "wall_ms": driver_analysis["wall_ms_each"],
                   "pids": driver_analysis["unique_pids"], "load_ms": driver_analysis["unique_load_ms_values"],
                   "final_decode_counts": driver_analysis["final_decode_count_after_each_transcribe"], "errors": driver_analysis["error_codes"]},
        "old": old_compare,
        "fixed_vs_driver": fixed_vs_driver,
        "failed_checks": [k for k, v in checks.items() if not v],
    }, ensure_ascii=False, indent=1))
    return 0 if all_passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
