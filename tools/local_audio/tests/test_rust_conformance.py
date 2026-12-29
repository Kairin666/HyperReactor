"""Optional cross-language conformance against the compiled Rust voice probe."""

from __future__ import annotations

import os
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from rust_conformance import run_conformance  # noqa: E402


def test_python_voice_mirrors_match_real_rust_gate_and_state():
    probe = os.environ.get("HR_AUDIO_GATE_PROBE")
    if not probe or not os.path.isfile(probe):
        pytest.skip("HR_AUDIO_GATE_PROBE not set to a built local_audio_voice_probe executable")
    report = run_conformance(probe)
    assert report["ok"] is True, report.get("mismatches") or report
    assert report["commands_sent"] >= 100
    assert report["gate_checks"] >= 15 and report["state_checks"] >= 50
    assert report["mismatch_count"] == 0
