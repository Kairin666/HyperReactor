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
| `cpu-sherpa-zipformer-int8-sapi-en-merge.json` | Explicit CPU sherpa-onnx int8 streaming zipformer on the en TTS: 8 partials, final exact uppercase, wall 184 ms for 3.535 s audio, RSS 145 MiB. |
| `rust-conformance.json` | Python mirrors vs compiled Rust VoiceGate/VoiceState: 125 commands, 18 gate checks, 107 state checks, 0 mismatches. |
| `model-manifest.json` | External model/sample URLs, revisions, sizes, SHA-256; runtime package pins. |
| `microphone-probe.json` | Real default microphone opened 0.5 s / 8000 frames returning stats only; loopback attempt failed (unsupported blocking WDM-KS); live-mic-ASR/co-residency explicitly unverified. |

Reproduce commands and measured caveats are in
[`../README.md`](../README.md). Committed summaries are exactly the files
written by `python -m local_audio run-wav --summary-out ...` (with evidence
names changed) plus `rust_conformance.py --report` and the manifest/probe
summaries. Local absolute cache paths are not recorded.
