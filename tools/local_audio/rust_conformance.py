"""Cross-language conformance: Python mirrors vs compiled Rust VoiceGate/VoiceState.

Run after building kernel/examples/local_audio_voice_probe.rs:

  python tools/local_audio/rust_conformance.py \
      --probe <external-cargo-target>/debug/examples/local_audio_voice_probe.exe \
      --report <optional external path>.json

Sends identical synthetic JSONL commands to the Rust probe and the Python
models and reports every field mismatch.  The probe drives the real
hyperreactor_kernel::voice::VoiceGate and VoiceState (not a Host); this is
construct/state conformance, while Host admission effects are pinned by
test_gate.py/test_pipeline.py mirrors and the existing Rust host tests.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from local_audio import VoiceGateError, VoiceGateMirror, VoiceStateMirror  # noqa: E402


def build_commands() -> list[dict[str, Any]]:
    cmds: list[dict[str, Any]] = []
    gate = lambda op, **kw: cmds.append({"cmd": "gate", "op": op, **kw})  # noqa: E731
    state = lambda op, **kw: cmds.append({"cmd": "state", "op": op, **kw})  # noqa: E731

    # -- checked gate construction (same expectations as Rust voice.rs unit tests)
    gate("query", seq=0, utterance_id=1, text="hi", confidence=None, at_us=10)
    gate("query", seq=1, utterance_id=0, text="hi", confidence=None, at_us=10)
    gate("query", seq=1, utterance_id=1, text="   ", confidence=None, at_us=10)
    gate("query", seq=1, utterance_id=1, confidence=None, at_us=10)
    gate("query", seq=1, utterance_id=1, text="hi", confidence=1.1, at_us=10)
    gate("query", seq=1, utterance_id=1, text="hi", confidence=-0.01, at_us=10)
    gate("query", seq=1, utterance_id=7, text="hello", confidence=0.75, at_us=10)
    gate("query_final", seq=2, utterance_id=7, text="hello final", confidence=0.8, at_us=20)
    gate("query_final", seq=0, utterance_id=1, text="hi", confidence=None, at_us=10)
    gate("query_final", seq=1, utterance_id=0, text="hi", confidence=None, at_us=10)
    gate("query_final", seq=1, utterance_id=1, text="  ", confidence=None, at_us=10)
    gate("redirect", seq=4, utterance_id=9, supersedes=[7], at_us=40)
    gate("redirect", seq=4, utterance_id=9, supersedes=[], at_us=40)
    gate("redirect", seq=4, utterance_id=9, supersedes=list(range(65)), at_us=40)
    gate("stop", seq=3, utterance_id=8, reason="safety", at_us=30)
    gate("stop", seq=4, utterance_id=8, reason="", at_us=31)
    gate("stop", seq=5, utterance_id=8, reason="x" * 257, at_us=32)
    gate("query", seq=6, utterance_id=8, text="hi", confidence=None, at_us=0)

    # -- pure VoiceState queue/merge/dedupe/final/Redirect pending removal
    cmds.append({"cmd": "init", "max_pending": 2, "max_utterance_bytes": 4})
    state("submit", seq=1, utterance_id=10, text="abcdef", confidence=None, at_us=100)
    state("submit", seq=2, utterance_id=10, text="final", confidence=0.9, at_us=110)
    state("submit", seq=3, utterance_id=10, text="fina", confidence=None, at_us=120)
    state("submit", seq=4, utterance_id=11, text="second", confidence=None, at_us=130)
    state("submit", seq=5, utterance_id=12, text="overflow", confidence=None, at_us=140)
    state("status")
    state("take", utterance_id=10)
    state("submit", seq=6, utterance_id=10, text="late partial", confidence=None, at_us=150)
    state("submit_final", seq=7, utterance_id=10, text="late final", confidence=None, at_us=160)
    state("supersede", ids=[11, 11, 999])
    state("submit", seq=8, utterance_id=11, text="again", confidence=None, at_us=170)
    state("submit", seq=8, utterance_id=11, text="replay", confidence=None, at_us=171)
    state("submit", seq=0, utterance_id=11, text="zero", confidence=None, at_us=172)
    state("submit", seq=9, utterance_id=13, text="x", confidence=None, at_us=180)
    state("submit_final", seq=10, utterance_id=13, text="closed", confidence=0.8, at_us=190)
    state("submit", seq=11, utterance_id=13, text="late", confidence=0.1, at_us=200)
    state("submit_final", seq=12, utterance_id=13, text="late final", confidence=None, at_us=210)
    state("take", utterance_id=13)
    state("submit_final", seq=13, utterance_id=13, text="after dispatch", confidence=None, at_us=220)
    state("submit", seq=14, utterance_id=14, text="nonfinal", confidence=None, at_us=230)
    state("take", utterance_id=14)
    state("submit_final", seq=15, utterance_id=14, text="final after dispatch", confidence=0.3, at_us=240)
    state("submit", seq=16, utterance_id=14, text="ordinary dup", confidence=None, at_us=250)
    state("submit", seq=17, utterance_id=15, text="abcdef", confidence=None, at_us=260)
    state("mark_finalized", utterance_id=15)
    state("mark_finalized", utterance_id=999)
    state("submit", seq=18, utterance_id=15, text="late", confidence=None, at_us=270)
    state("supersede", ids=[15, 999])
    state("submit", seq=19, utterance_id=15, text="late after supersede", confidence=None, at_us=280)
    state("clear")
    state("status")
    state("submit", seq=20, utterance_id=16, text="abcdef", confidence=None, at_us=290)
    state("submit_final", seq=21, utterance_id=16, text="ok", confidence=0.5, at_us=300)
    state("clear")
    state("submit", seq=22, utterance_id=16, text="late after clear", confidence=None, at_us=310)

    # -- known/finalized history eviction parity (max_pending=1 -> limit 32)
    cmds.append({"cmd": "init", "max_pending": 1, "max_utterance_bytes": 64})
    state("submit", seq=1, utterance_id=10, text="early", confidence=None, at_us=1)
    state("submit_final", seq=2, utterance_id=10, text="closed", confidence=0.9, at_us=2)
    state("take", utterance_id=10)
    for n in range(32):
        uid = 1000 + n
        state("submit", seq=100 + n, utterance_id=uid, text="new known id", confidence=None, at_us=200 + n)
        state("take", utterance_id=uid)
    state("submit", seq=200, utterance_id=10, text="reused after eviction", confidence=None, at_us=300)
    state("submit", seq=201, utterance_id=10, text="duplicate", confidence=None, at_us=301)
    state("status")
    return cmds


def python_response(gate: VoiceGateMirror, state: VoiceStateMirror | None, request: dict[str, Any]):
    """Return (response, possibly new state) for the Python mirror."""
    if request["cmd"] == "init":
        new_state = VoiceStateMirror(
            int(request.get("max_pending", 8)), int(request.get("max_utterance_bytes", 8192))
        )
        return {
            "ok": True,
            "max_pending": new_state.max_pending,
            "max_utterance_bytes": new_state.max_utterance_bytes,
        }, new_state
    if request["cmd"] == "gate":
        op = request.get("op")
        seq = int(request.get("seq", 0))
        utterance_id = int(request.get("utterance_id", 0))
        at_us = int(request.get("at_us", 0))
        confidence = request.get("confidence")
        try:
            if op in ("query", "query_final"):
                text = request.get("text")
                if text is None:
                    return {"ok": False, "error": "missing_transcript"}, state
                if op == "query_final":
                    indication = gate.query_final(seq, utterance_id, text, confidence, at_us)
                else:
                    indication = gate.query(seq, utterance_id, text, confidence, at_us)
            elif op == "redirect":
                indication = gate.redirect(seq, utterance_id, request.get("supersedes", []), at_us)
            elif op == "stop":
                indication = gate.stop(seq, utterance_id, request.get("reason"), at_us)
            else:
                return {"ok": False, "error": "unknown_gate_op"}, state
        except VoiceGateError as error:
            return {"ok": False, "error": error.code}, state
        return {"ok": True, "indication": indication.to_probe_dict()}, state

    assert state is not None
    op = request.get("op")
    if op in ("submit", "submit_final"):
        seq = int(request.get("seq", 0))
        uid = int(request.get("utterance_id", 0))
        at_us = int(request.get("at_us", 0))
        confidence = request.get("confidence")
        text = request.get("text")
        try:
            state.check_sequence(seq)
        except VoiceGateError as error:
            return {"ok": False, "error": error.code}, state
        try:
            acceptance, _ = state._submit(seq, uid, text, confidence, at_us, op == "submit_final")
        except VoiceGateError as error:
            return {"ok": False, "error": error.code}, state

        def pending_json(uid_: int):
            p = state.pending_of(uid_)
            if p is None:
                return None
            return {
                "seq": p.seq, "utterance_id": p.utterance_id, "text": p.text,
                "confidence": p.confidence, "at_us": p.at_us,
                "original_bytes": p.original_bytes, "truncated": p.truncated,
            }

        return {
            "ok": True,
            "acceptance": acceptance,
            "utterance_id": uid,
            "is_final": op == "submit_final",
            "finalized": state.is_finalized(uid),
            "pending_len": state.pending_len(),
            "pending": pending_json(uid),
        }, state

    def pending_json(uid_: int):
        p = state.pending_of(uid_)
        if p is None:
            return None
        return {
            "seq": p.seq, "utterance_id": p.utterance_id, "text": p.text,
            "confidence": p.confidence, "at_us": p.at_us,
            "original_bytes": p.original_bytes, "truncated": p.truncated,
        }

    if op == "take":
        uid = int(request.get("utterance_id", 0))
        before = pending_json(uid)
        taken = state.take_pending(uid)
        return {
            "ok": True,
            "taken": before if taken is not None else None,
            "pending_len": state.pending_len(),
            "finalized": state.is_finalized(uid),
        }, state
    if op == "supersede":
        removed = state.supersede_pending(request.get("ids", []))
        return {"ok": True, "removed": removed, "pending_len": state.pending_len()}, state
    if op == "clear":
        removed = state.clear_pending()
        return {"ok": True, "removed": removed, "pending_len": state.pending_len()}, state
    if op == "mark_finalized":
        uid = int(request.get("utterance_id", 0))
        marked = state.mark_finalized(uid)
        return {"ok": True, "marked": marked, "finalized": state.is_finalized(uid)}, state
    if op == "status":
        return {
            "ok": True,
            "pending_len": state.pending_len(),
            "pending": [pending_json(p.utterance_id) for p in state.pending()],
            "last_seq": state.last_seq,
        }, state
    return {"ok": False, "error": "unknown_state_op"}, state


def run_conformance(probe_path: str, timeout: int = 120) -> dict[str, Any]:
    commands = build_commands()
    payload = "\n".join(json.dumps(c, separators=(",", ":")) for c in commands) + "\n"
    proc = subprocess.run(
        [probe_path], input=payload, capture_output=True, text=True, encoding="utf-8", timeout=timeout
    )
    rust_lines = [line for line in proc.stdout.splitlines() if line.strip()]
    gate = VoiceGateMirror()
    state: VoiceStateMirror | None = None
    mismatches = []
    gate_checks = 0
    state_checks = 0
    if proc.returncode != 0:
        return {"ok": False, "error": f"probe_exit_{proc.returncode}", "stderr": proc.stderr[-1000:], "commands": len(commands)}
    if len(rust_lines) != len(commands):
        return {"ok": False, "error": "response_count_mismatch", "sent": len(commands), "received": len(rust_lines)}
    for i, (request, rust_line) in enumerate(zip(commands, rust_lines)):
        try:
            rust = json.loads(rust_line)
        except json.JSONDecodeError:
            rust = {"__unparsed__": rust_line}
        py, state = python_response(gate, state, request)
        if request["cmd"] == "gate":
            gate_checks += 1
        elif request["cmd"] in ("state", "init"):
            state_checks += 1
        if py != rust:
            mismatches.append({"index": i, "command": request, "python": py, "rust": rust})
    return {
        "ok": not mismatches,
        "schema": "hyperreactor.local_audio.rust_conformance/1",
        "probe": "kernel/examples/local_audio_voice_probe.rs (real VoiceGate + VoiceState)",
        "commands_sent": len(commands),
        "gate_checks": gate_checks,
        "state_checks": state_checks,
        "mismatches": mismatches[:20],
        "mismatch_count": len(mismatches),
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--probe", required=True)
    parser.add_argument("--report", default=None)
    args = parser.parse_args(argv)
    report = run_conformance(args.probe)
    if args.report:
        Path(args.report).write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(report, ensure_ascii=False))
    return 0 if report.get("ok") else 1


if __name__ == "__main__":
    raise SystemExit(main())
