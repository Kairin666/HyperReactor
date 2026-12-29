//! Independent local-audio conformance probe for the real Rust voice gate.
//!
//! This example is a thin JSONL driver over the public pure
//! `hyperreactor_kernel::voice::VoiceGate` and `VoiceState`.  It does not start
//! a Host, transport, archive or device and is not an ASR/microphone backend.
//! The Python local-audio tests can feed the same synthetic commands to this
//! binary and to their mirror to compare checked construction, queue merge,
//! explicit final closure, Redirect pending removal and dedupe results.
//!
//! Build/run:
//!   cargo build --locked --offline --manifest-path kernel/Cargo.toml \
//!     --example local_audio_voice_probe
//!   ... \kernel\target\debug\examples\local_audio_voice_probe.exe < commands.jsonl
//!
//! Protocol: one JSON object per line, one response per line.
//!   {"cmd":"init","max_pending":8,"max_utterance_bytes":8192}
//!   {"cmd":"gate","op":"query|query_final|redirect|stop", ...}
//!   {"cmd":"state","op":"submit|take|supersede|clear|mark_finalized|status", ...}
//!   {"cmd":"quit"}

use hyperreactor_kernel::voice::{QueryAcceptance, VoiceError, VoiceGate, VoiceState};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

fn error_value(error: VoiceError) -> Value {
    json!({"ok": false, "error": error.code()})
}

fn run_gate(gate: VoiceGate, request: &Value) -> Value {
    let op = request.get("op").and_then(Value::as_str).unwrap_or("");
    let seq = request.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let utterance_id = request
        .get("utterance_id")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let at_us = request.get("at_us").and_then(Value::as_u64).unwrap_or(0);
    let confidence = request.get("confidence").and_then(Value::as_f64);
    let text = request.get("text").and_then(Value::as_str);
    let result = match op {
        "query" | "query_final" => {
            let Some(text) = text else {
                return json!({"ok": false, "error": "missing_transcript"});
            };
            let built = if op == "query_final" {
                gate.query_final(seq, utterance_id, text, confidence, at_us)
            } else {
                gate.query(seq, utterance_id, text, confidence, at_us)
            };
            match built {
                Ok(ind) => Ok(json!({
                    "kind": "query", "seq": ind.seq(), "utterance_id": ind.utterance_id(),
                    "at_us": ind.at_us(), "text": ind.text(), "confidence": ind.confidence(),
                    "is_final": ind.is_final(),
                })),
                Err(error) => Err(error),
            }
        }
        "redirect" => {
            let ids: Vec<u64> = request
                .get("supersedes")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default();
            match gate.redirect(seq, utterance_id, &ids, at_us) {
                Ok(ind) => Ok(json!({
                    "kind": "redirect", "seq": ind.seq(), "utterance_id": ind.utterance_id(),
                    "at_us": ind.at_us(), "supersedes": ids, "is_final": ind.is_final(),
                })),
                Err(error) => Err(error),
            }
        }
        "stop" => {
            let reason = request.get("reason").and_then(Value::as_str);
            match gate.stop(seq, utterance_id, reason, at_us) {
                Ok(ind) => Ok(json!({
                    "kind": "stop", "seq": ind.seq(), "utterance_id": ind.utterance_id(),
                    "at_us": ind.at_us(), "reason": match ind.kind() {
                        hyperreactor_kernel::voice::VoiceKind::Stop { reason } => reason.clone(),
                        _ => None,
                    }, "is_final": ind.is_final(),
                })),
                Err(error) => Err(error),
            }
        }
        _ => return json!({"ok": false, "error": "unknown_gate_op"}),
    };
    match result {
        Ok(indication) => json!({"ok": true, "indication": indication}),
        Err(error) => error_value(error),
    }
}

fn pending_json(state: &VoiceState, utterance_id: u64) -> Value {
    match state.pending_of(utterance_id) {
        Some(p) => json!({
            "seq": p.seq, "utterance_id": p.utterance_id, "text": p.text,
            "confidence": p.confidence, "at_us": p.at_us,
            "original_bytes": p.original_bytes, "truncated": p.truncated,
        }),
        None => Value::Null,
    }
}

fn run_state(state: &mut VoiceState, request: &Value) -> Value {
    let op = request.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "submit" | "submit_final" => {
            let seq = request.get("seq").and_then(Value::as_u64).unwrap_or(0);
            let utterance_id = request
                .get("utterance_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let at_us = request.get("at_us").and_then(Value::as_u64).unwrap_or(0);
            let confidence = request.get("confidence").and_then(Value::as_f64);
            let text = request.get("text").and_then(Value::as_str);
            if let Err(error) = state.check_sequence(seq) {
                return error_value(error);
            }
            let submitted = if op == "submit_final" {
                state.submit_query_final(seq, utterance_id, text, confidence, at_us)
            } else {
                state.submit_query(seq, utterance_id, text, confidence, at_us)
            };
            match submitted {
                Ok(QueryAcceptance::New { utterance_id }) => json!({
                    "ok": true, "acceptance": "new", "utterance_id": utterance_id,
                    "is_final": op == "submit_final", "finalized": state.is_finalized(utterance_id),
                    "pending_len": state.pending_len(), "pending": pending_json(state, utterance_id),
                }),
                Ok(QueryAcceptance::Updated { utterance_id }) => json!({
                    "ok": true, "acceptance": "updated", "utterance_id": utterance_id,
                    "is_final": op == "submit_final", "finalized": state.is_finalized(utterance_id),
                    "pending_len": state.pending_len(), "pending": pending_json(state, utterance_id),
                }),
                Ok(QueryAcceptance::Duplicate { utterance_id }) => json!({
                    "ok": true, "acceptance": "duplicate", "utterance_id": utterance_id,
                    "is_final": op == "submit_final", "finalized": state.is_finalized(utterance_id),
                    "pending_len": state.pending_len(), "pending": pending_json(state, utterance_id),
                }),
                Err(error) => error_value(error),
            }
        }
        "take" => {
            let utterance_id = request
                .get("utterance_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let before = pending_json(state, utterance_id);
            let taken = state.take_pending(utterance_id);
            json!({
                "ok": true, "taken": if taken.is_some() { before } else { Value::Null },
                "pending_len": state.pending_len(), "finalized": state.is_finalized(utterance_id),
            })
        }
        "supersede" => {
            let ids: Vec<u64> = request
                .get("ids")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default();
            let removed = state.supersede_pending(&ids);
            json!({"ok": true, "removed": removed, "pending_len": state.pending_len()})
        }
        "clear" => {
            let ids = state.clear_pending();
            json!({"ok": true, "removed": ids, "pending_len": state.pending_len()})
        }
        "mark_finalized" => {
            let utterance_id = request
                .get("utterance_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let marked = state.mark_finalized(utterance_id);
            json!({"ok": true, "marked": marked, "finalized": state.is_finalized(utterance_id)})
        }
        "status" => {
            let pending: Vec<Value> = state
                .pending()
                .map(|p| {
                    json!({
                        "seq": p.seq, "utterance_id": p.utterance_id, "text": p.text,
                        "confidence": p.confidence, "at_us": p.at_us,
                        "original_bytes": p.original_bytes, "truncated": p.truncated,
                    })
                })
                .collect();
            json!({
                "ok": true, "pending_len": state.pending_len(), "pending": pending,
                "last_seq": state.last_seq(),
            })
        }
        _ => json!({"ok": false, "error": "unknown_state_op"}),
    }
}

fn main() {
    let gate = VoiceGate::local();
    let mut state = VoiceState::new(8, 8192);
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Err(_) => json!({"ok": false, "error": "invalid_json"}),
            Ok(request) => match request.get("cmd").and_then(Value::as_str) {
                Some("init") => {
                    let max_pending = request
                        .get("max_pending")
                        .and_then(Value::as_u64)
                        .unwrap_or(8) as usize;
                    let max_utterance_bytes = request
                        .get("max_utterance_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(8192) as usize;
                    state = VoiceState::new(max_pending, max_utterance_bytes);
                    json!({"ok": true, "max_pending": state.max_pending(), "max_utterance_bytes": state.max_utterance_bytes()})
                }
                Some("gate") => run_gate(gate, &request),
                Some("state") => run_state(&mut state, &request),
                Some("quit") => {
                    let _ = writeln!(stdout, "{}", json!({"ok": true, "bye": true}));
                    let _ = stdout.flush();
                    break;
                }
                _ => json!({"ok": false, "error": "unknown_cmd"}),
            },
        };
        let _ = writeln!(stdout, "{}", response);
        let _ = stdout.flush();
    }
}
