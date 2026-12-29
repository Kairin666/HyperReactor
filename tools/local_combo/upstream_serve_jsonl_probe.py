#!/usr/bin/env python3
"""Raw counterexample: unmodified upstream `python -m local_audio serve-jsonl` with two consecutive transcribes.

The first transcribe succeeds; run_wav() ends in worker.finish() ->
pipeline.flush(), which closes the pipeline/VAD.  The second transcribe op
therefore returns {"event":"error","code":"PipelineClosedError"}.  The upstream
tool was not modified (task constraint); co-residency measurement uses the
additive asr_resident_driver.py in this directory.

No usernames/paths are embedded; paths come from args or the HR_* env vars.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from combo_bench import Config, DEFAULT_OUT_DIR, DEFAULT_TAG, add_common_args, write_json  # noqa: E402


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    add_common_args(ap)
    args = ap.parse_args()
    cfg = Config(args)
    argv = cfg.asr_upstream_argv(cfg.asr_budget_mib)
    lines = [
        {"op": "transcribe", "wav": str(cfg.wav), "pace": False},
        {"op": "transcribe", "wav": str(cfg.wav), "pace": False},
        {"op": "shutdown"},
    ]
    payload = "".join(json.dumps(x, ensure_ascii=False) + "\n" for x in lines)
    import subprocess
    import time
    import platform

    started = time.perf_counter()
    try:
        proc = subprocess.run(
            argv, cwd=str(HERE.parents[1] / "tools" / "local_audio"), env=cfg.child_env(),
            input=payload, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=240,
        )
        stdout, stderr, exit_code = proc.stdout, proc.stderr, proc.returncode
    except subprocess.TimeoutExpired as error:
        stdout = error.stdout or ""
        stderr = error.stderr or ""
        exit_code = None
    elapsed_ms = round((time.perf_counter() - started) * 1000.0, 1)
    responses = []
    nonjson = []
    for line in (stdout or "").splitlines():
        if not line.strip():
            continue
        try:
            responses.append(json.loads(line))
        except json.JSONDecodeError:
            nonjson.append(line.strip()[:1000])
    summary_responses = []
    for r in responses:
        if not isinstance(r, dict):
            continue
        entry = {"event": r.get("event")}
        for k in ("code", "message", "wall_ms", "finals", "event_counts", "error", "details"):
            if k in r:
                entry[k] = r[k]
        if isinstance(r.get("stats"), dict):
            entry["stats_vram"] = r["stats"].get("vram")
            entry["stats_process"] = r["stats"].get("process")
        summary_responses.append(entry)
    evidence = {
        "evidence": "upstream_serve_jsonl_two_transcribe_counterexample",
        "schema": "hyperreactor.local_combo.upstream_probe/1",
        "argv_display": cfg.argv_display(argv),
        "cwd_display": "tools/local_audio",
        "note": "unmodified upstream CLI; same process, two consecutive transcribe ops; the first succeeds, the second fails because the pipeline was closed by the first finish()",
        "stdout_responses": responses,
        "stdout_summary": summary_responses,
        "non_json_stdout": nonjson,
        "stderr_tail": (stderr or "").splitlines()[-30:],
        "exit_code": exit_code,
        "elapsed_ms": elapsed_ms,
        "host": {"platform": platform.platform(), "python": sys.version.split()[0]},
        "config_display": cfg.display(),
    }
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"upstream-serve-jsonl-two-transcribes-{cfg.tag}.json"
    cleaned = cfg.scrub_obj(evidence)
    text = json.dumps(cleaned, ensure_ascii=False, indent=1) + "\n"
    assert str(Path.home()) not in text
    path.write_text(text, encoding="utf-8")
    print(json.dumps({"path": str(path.name), "responses": [(x.get("event"), x.get("code"), x.get("wall_ms"), len(x.get("finals", []) if isinstance(x.get("finals"), list) else [])) for x in responses], "exit_code": exit_code}, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
