#!/usr/bin/env python3
"""One-command reproduction of the budget-modes follow-up (max_bytes, max_tokens, pinned, combos).

Steps:
  1. synth_ui.py (same deterministic corpus; skipped with --skip-synth or when present?)
  2. cargo run --release --example bench_dynamic_media_budget -> results/raw_budget_modes.json
  3. analyze_budget_modes.py -> summary_budget_modes*.csv + report_tables_budget_modes.md
  4. environment collector (shared with run_dynamic_media.py)

This suite makes NO OCR call and NO network call: the real Host is paired with an
offline HttpBackend Recorder that reads the actual next-request req.body.
The canonical raw_request_budget.json / raw_measurements.json are NOT overwritten.
"""
from __future__ import annotations

import argparse
import sys
from pathlib import Path

from run_dynamic_media import DEFAULT_RESULTS, DEFAULT_WORK, HERE, REPO, collect_environment, run


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--work-dir", default=str(DEFAULT_WORK))
    parser.add_argument("--results", default=str(DEFAULT_RESULTS))
    parser.add_argument("--scene", default="multi_region")
    parser.add_argument("--encodings", default="raw,grid")
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--warmups", type=int, default=1)
    parser.add_argument("--quality", type=int, default=90)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--skip-synth", action="store_true")
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--skip-analyze", action="store_true")
    args = parser.parse_args()

    work = Path(args.work_dir).resolve()
    results = Path(args.results).resolve()
    corpus = work / "corpus"
    results.mkdir(parents=True, exist_ok=True)
    work.mkdir(parents=True, exist_ok=True)

    if not args.skip_synth:
        run([sys.executable, HERE / "synth_ui.py", "--out", corpus])
    raw = results / "raw_budget_modes.json"
    if not args.skip_build:
        run([
            "cargo", "run", "--offline", "--locked", "--manifest-path", REPO / "kernel" / "Cargo.toml",
            "--all-features", "--release", "--example", "bench_dynamic_media_budget", "-j", args.jobs, "--",
            "--manifest", corpus / "manifest.json", "--out", raw,
            "--scene", args.scene, "--encodings", args.encodings,
            "--repeats", args.repeats, "--warmups", args.warmups, "--quality", args.quality,
        ])
    if not args.skip_analyze:
        run([sys.executable, HERE / "analyze_budget_modes.py", "--raw", raw, "--out-dir", results])
    collect_environment(results, work)
    print("dynamic-media budget-modes follow-up complete")


if __name__ == "__main__":
    main()
