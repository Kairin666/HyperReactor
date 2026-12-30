# Local audio evidence index

All files here are sanitised summaries, never audio or model binaries. They
contain only synthetic/public-domain sample text, hashes, sizes, timestamps,
ack kinds/reasons, latency/VRAM/RSS statistics and path-free model metadata.
Raw microphone audio was never written or returned.

| File | What it proves |
| --- | --- |
| `gpu-faster-whisper-tiny-sapi-en-merge.json` | Real GPU tiny float16 on synthetic en TTS: 7 revised partials → final exact; Queued→Updated×6→Finalized; post-finish admission sends final merged text. |
| `gpu-faster-whisper-tiny-sapi-en-paced-merge.json` | Same input paced over 3.5 s real-time schedule (wall 3.501 s); stats/latency/VRAM. |
| `gpu-faster-whisper-tiny-sapi-zh-merge.json` | Real GPU tiny on synthetic zh TTS: two VAD utterances, 9 partials + 2 finals, both admitted final texts (Traditional script). |
| `gpu-faster-whisper-tiny-two-turn-barge-redirect.json` | Two synthetic turns, admission open: round 1 accepted on first partial; second speech onset → Redirected supersedes [1001], cancels round 1; new utterance accepted round 2. |
| `gpu-faster-whisper-tiny-two-turn-barge-stop.json` | Same two turns with Stop: Stopped(voice_stop) at second speech onset; new-utterance partials/final Rejected(estopped); only one dispatched request. |
| `cpu-sherpa-zipformer-int8-sapi-en-merge.json` | Explicit CPU sherpa-onnx int8 streaming zipformer on the en TTS: 8 partials, final exact uppercase, wall 172 ms for 3.535 s audio, RSS 145.7 MiB. |
| `loopback-wasapi-sapi-en-sherpa.json` | **Real hardware WASAPI loopback** (manual, not default test): synthetic SAPI TTS WAV played by winsound to default speaker, captured via soundcard 0.4.6 (`wasapi_loopback`), 4.5 s / 72,000 frames / 45 chunks -> real Silero + sherpa CPU: 8 partials, final exact, wall 4615.9 ms, RSS 154.4 MiB; raw_audio_saved=false, no raw samples/paths. |
| `loopback-wasapi-probe.json` | Stats-only loopback probe of the same synthetic playback: opened=true, 72,000 frames, 4.5 s, RMS −12.44 dBFS, peak 0.99255, raw_audio_saved=false, error=null. |
| `rust-conformance.json` | Python mirrors vs compiled Rust VoiceGate/VoiceState: 125 commands, 18 gate checks, 107 state checks, 0 mismatches. |
| `model-manifest.json` | External model/sample URLs, revisions, sizes, SHA-256; runtime package pins; upstream license metadata with source URLs and caveats (Silero MIT; Systran tiny/tiny.en MIT; sherpa Apache-2.0 with archive-no-license caveat). |
| `microphone-probe.json` | Real default microphone opened 0.5 s / 8000 frames returning stats only; loopback attempt failed (unsupported blocking WDM-KS); live-mic-ASR/co-residency explicitly unverified. |

Reproduce commands and measured caveats are in
[`../README.md`](../README.md). Committed summaries are exactly the files
written by `python -m local_audio run-wav --summary-out ...` (with evidence
names changed) plus `rust_conformance.py --report` and the manifest/probe
summaries. Local absolute cache paths are not recorded.

## Post-review regeneration (2026-12-30)

All six run summaries (`gpu-*merge`, `gpu-*redirect`, `gpu-*stop`, `cpu-*merge`)
were regenerated with the fixed code after independent review. Queue stats now
report the real `max_len_observed: 1` (not capacity 64); every summary has
`host.expired_pending: 0` because the runs finish well inside TTL; summary
`source.provenance` is an explicit caller-asserted synthetic-TTS label (not
inferred). `stats.queue.current_len == 0` and offered == queued == drained ==
emitted events for these auto-drain runs. Numbers (wall, latency, load, VRAM,
RSS) differ from the pre-review committed summaries because those runs were
re-executed on the shared GPU; README records the regenerated figures.

These `acks` come from the Python `VoiceHostMirror` (a pinned subset), not
from a live Rust Host. Pending-admission TTL rechecks are a prototype-local
stricter guard in that mirror, not Rust Host behavior; evidence runs had zero
expired items. Summary files include host-local `process.pid` (no path/user) —
strip it if a stricter policy requires no runtime identifiers.
## WASAPI loopback evidence (2026-12-30)

Optional dependency installed only in the external cache venv: soundcard 0.4.6
(`requirements-optional.txt`); winsound is Windows stdlib. The loopback
summary/probe were produced by the real CLI on this machine's default speaker
route with synthetic local SAPI TTS playback; they contain no device names, IDs,
paths or raw samples. Default pytest never opens soundcard/real audio and never
requires the optional dependency (fake soundcard/winsound tests only).
