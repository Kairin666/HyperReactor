#!/usr/bin/env python3
"""One-command reproduction of the request-level max_images follow-up.

Steps:
  1. synth_ui.py (reuses/creates the same 6-scene corpus used by bench_dynamic_media)
  2. cargo run --release --example bench_dynamic_media_request  -> results/raw_request_budget.json
  3. analyze_request.py                                      -> request CSVs + report_tables_request.md
  4. environment.json collector (shared with run_dynamic_media.py)

This follow-up makes no OCR or network call. It runs the real Host with an offline
HttpBackend Recorder and measures the actual serialized next-request body.
Use --skip-synth/--skip-build/--skip-analyze to reuse a completed stage.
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
    parser.add_argument("--requested", default="2,4,8")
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
    raw_request = results / "raw_request_budget.json"
    if not args.skip_build:
        run([
            "cargo", "run", "--offline", "--locked", "--manifest-path", REPO / "kernel" / "Cargo.toml",
            "--all-features", "--release", "--example", "bench_dynamic_media_request", "-j", args.jobs, "--",
            "--manifest", corpus / "manifest.json", "--out", raw_request,
            "--scene", args.scene, "--requested", args.requested, "--encodings", args.encodings,
            "--repeats", args.repeats, "--warmups", args.warmups, "--quality", args.quality,
        ])
    if not args.skip_analyze:
        run([sys.executable, HERE / "analyze_request.py", "--request", raw_request, "--out-dir", results])
    collect_environment(results, work)
    print("dynamic-media request-budget benchmark complete")


if __name__ == "__main__":
    main()
