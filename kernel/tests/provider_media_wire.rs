//! Offline contract tests for the pluggable provider wire seam and the
//! bounded OpenAI Chat Completions wire.
//!
//! Every HTTP backend in this file is an in-memory recorder: request bytes
//! are inspected locally and responses come from a synthetic SSE byte
//! buffer. No socket is opened and no credential is read.

use hyperreactor_kernel::{
    Rights, Ring,
    contract::config::Protocol,
    host::{
        Host, HostDeps, ManualClock,
        assembly::PreparedImage,
        config::{HostConfig, ResolvedModel},
        testing::{RecordingDevice, perf},
    },
    media::frame::Annotation,
    transport::{
        CancelToken, HttpBackend, HttpFailure, HttpRequest, HttpTransport, ModelCapabilities, ModelRequest,
        ModelRoute, ModelRouter, ModelTransport, ProviderConfig, TransportError, TransportEvent, Wire, WireAdapter, WireRequest,
        PreparedImages, build_body, testing::collect,
        wire::{CHAT_COMPLETIONS_WIRE_ID, RESPONSES_WIRE_ID},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    io::{Cursor, Read},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(10);
const NOW: u64 = 1_000_000;

// ---------------------------------------------------------------------------
// In-memory HTTP backends.
// ---------------------------------------------------------------------------

struct RecordedBackend {
    posts: mpsc::Sender<HttpRequest>,
    reply: Vec<u8>,
}

impl HttpBackend for RecordedBackend {
    fn open(&self, request: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        self.posts.send(request.clone()).expect("test receiver alive");
        Ok(Box::new(Cursor::new(self.reply.clone())))
    }

    fn direct_connect_us(&self) -> Option<u64> {
        Some(11)
    }

    fn interrupt(&self) {}
}

fn transport(provider: ProviderConfig, reply: Vec<u8>) -> (HttpTransport, mpsc::Receiver<HttpRequest>, Arc<AtomicUsize>) {
    let (posts, received) = mpsc::channel();
    let opens = Arc::new(AtomicUsize::new(0));
    let counter = opens.clone();
    let http = HttpTransport::with_backend(
        provider,
        "offline-fixture-key",
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::new(RecordedBackend { posts: posts.clone(), reply: reply.clone() })
        }),
    );
    (http, received, opens)
}

fn chat_provider() -> ProviderConfig {
    ProviderConfig {
        name: "local-chat".into(),
        endpoint: "http://127.0.0.1:9/v1/chat/completions".into(),
        wire: Wire::chat_completions(),
        ..ProviderConfig::deepseek_official()
    }
}

fn responses_provider() -> ProviderConfig {
    ProviderConfig {
        name: "responses-test".into(),
        endpoint: "http://127.0.0.1:9/v1/responses".into(),
        wire: Wire::responses(),
        ..ProviderConfig::deepseek_official()
    }
}

fn router_for(provider: ProviderConfig, capabilities: ModelCapabilities, http: &HttpTransport) -> ModelRouter {
    ModelRouter::new(vec![ModelRoute::new(provider, capabilities, Arc::new(http.clone()))])
}

// ---------------------------------------------------------------------------
// Chat SSE fixture builders.
// ---------------------------------------------------------------------------

fn chunk(delta: Value, finish_reason: Option<&str>) -> String {
    json!({
        "id": "chatcmpl-offline",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "qwen-vl",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    })
    .to_string()
}

fn usage_chunk() -> String {
    json!({
        "id": "chatcmpl-offline",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "qwen-vl",
        "choices": [],
        "usage": {
            "prompt_tokens": 7,
            "completion_tokens": 2,
            "total_tokens": 9,
            "prompt_tokens_details": {"cached_tokens": 5},
        },
    })
    .to_string()
}

fn sse(frames: &[String], done: bool) -> Vec<u8> {
    let mut out = String::new();
    for frame in frames {
        out.push_str("data: ");
        out.push_str(frame);
        out.push_str("\n\n");
    }
    if done {
        out.push_str("data: [DONE]\n\n");
    }
    out.into_bytes()
}

fn simple_stop_sse() -> Vec<u8> {
    sse(
        &[
            chunk(json!({"role": "assistant", "content": ""}), None),
            chunk(json!({}), Some("stop")),
        ],
        true,
    )
}

fn responses_completed_sse() -> Vec<u8> {
    b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":null}}\n\n".to_vec()
}

fn reply_of(events: &[TransportEvent]) -> &'static str {
    match events.last() {
        Some(TransportEvent::Completed { .. }) => "completed",
        Some(TransportEvent::Failed { .. }) => "failed",
        Some(TransportEvent::Cancelled) => "cancelled",
        _ => "open",
    }
}

// ---------------------------------------------------------------------------
// 1. Chat Completions request body: positive multimodal mapping.
// ---------------------------------------------------------------------------

#[test]
fn chat_wire_maps_text_image_audio_and_http_bytes_equal_build_body() {
    let provider = chat_provider();
    let input = vec![
        json!({"role": "system", "content": "system rule"}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "earlier"}]}),
        json!({"role": "assistant", "content": [{"type": "output_text", "text": "prior answer", "annotations": []}]}),
        json!({"role": "user", "content": [
            {"type": "input_text", "text": "What is in the image and clip?"},
            {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "high"},
            {"type": "input_image", "image_url": "data:image/jpeg;base64,BBBB"},
            {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="},
            {"type": "text", "text": "(note)"}
        ]}),
        json!({"role": "user", "content": [{"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}}]}),
        json!({"role": "developer", "content": "dev rule"}),
    ];
    let mut request = ModelRequest::new("qwen-vl", "local-chat", input);
    request.instructions = Some("follow protocol".into());
    request.effort = Some("low".into());
    request.max_output = Some(64);

    let body = build_body(&provider, &request).expect("chat wire accepts text, image and audio");
    assert_eq!(body["model"], "qwen-vl");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["max_tokens"], 64);
    assert_eq!(body["reasoning_effort"], "low");
    assert!(body.get("input").is_none(), "Responses input must not leak onto the Chat wire");
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
    assert_eq!(body["messages"], json!([
        {"role": "system", "content": "follow protocol"},
        {"role": "system", "content": "system rule"},
        {"role": "user", "content": "earlier"},
        {"role": "assistant", "content": "prior answer"},
        {"role": "user", "content": [
            {"type": "text", "text": "What is in the image and clip?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA", "detail": "high"}},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,BBBB"}},
            {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}},
            {"type": "text", "text": "(note)"}
        ]},
        {"role": "user", "content": [
            {"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}}
        ]},
        {"role": "developer", "content": "dev rule"}
    ]));
    assert_eq!(body["messages"].as_array().unwrap().len(), 7);

    // The HTTP path must emit exactly the text form of the same Value.
    let built_bytes = serde_json::to_string(&body).unwrap();
    let (http, received, _) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider.clone(), ModelCapabilities::all(), &http);
    router.check_request(&request).expect("preflight accepts the multimodal request");
    let events = collect(router.stream(request, CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    let post = received.recv_timeout(WAIT).expect("one recorded POST");
    assert_eq!(post.url, "http://127.0.0.1:9/v1/chat/completions");
    assert_eq!(post.authorization, "Bearer offline-fixture-key");
    assert_eq!(post.accept.as_deref(), Some("text/event-stream"));
    assert_eq!(post.body.as_str(), built_bytes, "HTTP bytes and build_body JSON text agree exactly");
    assert!(received.try_recv().is_err());
    hostless_shutdown(&http);
}

fn hostless_shutdown(http: &HttpTransport) {
    assert!(http.wait_quiescent(WAIT), "transport worker must settle");
}

#[test]
fn chat_wire_accepts_an_inert_catalog_with_tool_choice_none_and_omits_it() {
    let provider = chat_provider();
    let mut request = ModelRequest::text("qwen-vl", "local-chat", "hello");
    request.tools = Some(vec![json!({"type": "function", "name": "click", "parameters": {}})]);
    request.tool_choice = Some("none".into());
    let body = build_body(&provider, &request).expect("tool_choice=none makes the catalog inert");
    assert!(body.get("tools").is_none(), "the Chat wire never transmits a tool menu");
    assert!(body.get("tool_choice").is_none());
    assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));

    let (http, received, _) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider, ModelCapabilities::all(), &http);
    let events = collect(router.stream(request, CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    let post = received.recv_timeout(WAIT).unwrap();
    let raw: Value = serde_json::from_str(&post.body).unwrap();
    assert!(raw.get("tools").is_none() && raw.get("tool_choice").is_none());
    hostless_shutdown(&http);
}

// ---------------------------------------------------------------------------
// 2. Chat SSE streaming: positive subset and terminal failure modes.
// ---------------------------------------------------------------------------

#[test]
fn chat_sse_stream_delivers_text_reasoning_and_normalized_usage_through_http() {
    let provider = chat_provider();
    let reply = sse(
        &[
            chunk(json!({"role": "assistant", "content": ""}), None),
            chunk(json!({"reasoning_content": "think "}), None),
            chunk(json!({"content": "Hel"}), None),
            chunk(json!({"content": "lo"}), None),
            chunk(json!({}), Some("stop")),
            usage_chunk(),
        ],
        true,
    );
    let (http, received, _) = transport(provider.clone(), reply);
    let router = router_for(provider, ModelCapabilities::all(), &http);
    let events = collect(router.stream(ModelRequest::text("qwen-vl", "local-chat", "hi"), CancelToken::new()));
    let expected_usage = json!({
        "prompt_tokens": 7,
        "completion_tokens": 2,
        "total_tokens": 9,
        "input_tokens": 7,
        "output_tokens": 2,
        "prompt_tokens_details": {"cached_tokens": 5},
    });
    assert_eq!(
        events,
        vec![
            TransportEvent::ReasoningDelta("think ".to_owned()),
            TransportEvent::TextDelta("Hel".to_owned()),
            TransportEvent::TextDelta("lo".to_owned()),
            TransportEvent::Completed { usage: Some(expected_usage) },
        ]
    );
    let post = received.recv_timeout(WAIT).expect("one recorded POST");
    assert_eq!(post.url, "http://127.0.0.1:9/v1/chat/completions");
    assert_eq!(post.accept.as_deref(), Some("text/event-stream"));
    let stats = http.stats();
    assert_eq!((stats.requests, stats.completed, stats.failed), (1, 1, 0));
    hostless_shutdown(&http);
}

#[test]
fn chat_stream_without_done_completes_after_finish_reason_stop_with_usage() {
    let provider = chat_provider();
    let reply = sse(
        &[
            chunk(json!({"role": "assistant", "content": ""}), None),
            chunk(json!({"content": "answer"}), None),
            chunk(json!({}), Some("stop")),
            usage_chunk(),
        ],
        false,
    );
    let (http, _received, _) = transport(provider.clone(), reply);
    let router = router_for(provider, ModelCapabilities::all(), &http);
    let events = collect(router.stream(ModelRequest::text("qwen-vl", "local-chat", "hi"), CancelToken::new()));
    assert_eq!(
        events,
        vec![
            TransportEvent::TextDelta("answer".to_owned()),
            TransportEvent::Completed {
                usage: Some(json!({
                    "prompt_tokens": 7, "completion_tokens": 2, "total_tokens": 9,
                    "input_tokens": 7, "output_tokens": 2,
                    "prompt_tokens_details": {"cached_tokens": 5}
                }))
            },
        ]
    );
    assert_eq!(http.stats().completed, 1);
    hostless_shutdown(&http);
}

#[test]
fn chat_stream_unsupported_or_malformed_shapes_fail_closed() {
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "length truncation is a failed round, not a silent completion",
            sse(
                &[
                    chunk(json!({"role": "assistant"}), None),
                    chunk(json!({"content": "cut"}), None),
                    chunk(json!({}), Some("length")),
                ],
                true,
            ),
            "finish_reason=length",
        ),
        (
            "content_filter is a failed round",
            sse(&[chunk(json!({}), Some("content_filter"))], true),
            "finish_reason=content_filter",
        ),
        (
            "finish_reason=tool_calls is refused",
            sse(&[chunk(json!({}), Some("tool_calls"))], true),
            "tool calls are not supported",
        ),
        (
            "a tool_calls delta is refused even before stop",
            sse(
                &[
                    chunk(json!({"role": "assistant"}), None),
                    chunk(json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{}"}}]}), None),
                ],
                true,
            ),
            "tool calls are not supported",
        ),
        (
            "a malformed JSON chunk after a chat frame fails",
            {
                let mut reply = sse(&[chunk(json!({"role": "assistant"}), None)], false);
                reply.extend_from_slice(b"data: {not json}\n\n");
                reply
            },
            "payload is not JSON",
        ),
        (
            "EOF before finish_reason is incomplete",
            sse(&[chunk(json!({"content": "partial"}), None)], false),
            "incomplete stream",
        ),
        (
            "[DONE] without finish_reason is invalid",
            sse(&[chunk(json!({"content": "partial"}), None)], true),
            "without finish_reason",
        ),
        (
            "a refusal delta is not dropped",
            sse(&[chunk(json!({"refusal": "I cannot"}), None), chunk(json!({}), Some("stop"))], true),
            "unsupported non-text output",
        ),
        (
            "a non-assistant role is refused",
            sse(&[chunk(json!({"role": "tool", "content": "x"}), None), chunk(json!({}), Some("stop"))], true),
            "role is not assistant",
        ),
        (
            "multiple choices are refused",
            {
                let frame = json!({
                    "object": "chat.completion.chunk",
                    "choices": [
                        {"index": 0, "delta": {"content": "a"}, "finish_reason": null},
                        {"index": 1, "delta": {"content": "b"}, "finish_reason": "stop"}
                    ]
                }).to_string();
                sse(&[frame], true)
            },
            "multiple choices",
        ),
        (
            "an unknown non-null delta field is refused rather than dropped",
            sse(&[chunk(json!({"role": "assistant", "thinking_extra": "hidden"}), None)], true),
            "unsupported field",
        ),
        (
            "a streaming error object becomes Failed",
            {
                let mut reply = sse(&[chunk(json!({"role": "assistant"}), None)], false);
                reply.extend_from_slice(b"data: {\"error\":{\"message\":\"quota exceeded\",\"code\":\"quota\"}}\n\n");
                reply
            },
            "quota exceeded",
        ),
        (
            "late content after finish_reason stop is a protocol failure",
            sse(
                &[
                    chunk(json!({"role": "assistant"}), None),
                    chunk(json!({"content": "answer"}), None),
                    chunk(json!({}), Some("stop")),
                    chunk(json!({"content": "LATE"}), None),
                ],
                true,
            ),
            "chat delta content after finish_reason",
        ),
        (
            "late reasoning after finish_reason stop is a protocol failure",
            sse(
                &[
                    chunk(json!({"role": "assistant"}), None),
                    chunk(json!({"content": "answer"}), None),
                    chunk(json!({}), Some("stop")),
                    chunk(json!({"reasoning_content": "LATE"}), None),
                ],
                true,
            ),
            "reasoning delta after finish_reason",
        ),
        (
            "a truncated trailing frame after stop is an incomplete stream, not Completed",
            {
                let mut reply = sse(
                    &[
                        chunk(json!({"role": "assistant"}), None),
                        chunk(json!({"content": "answer"}), None),
                        chunk(json!({}), Some("stop")),
                    ],
                    false,
                );
                reply.extend_from_slice(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"usage\":");
                reply
            },
            "connection closed inside an event",
        ),
    ];
    for (name, reply, needle) in cases {
        let provider = chat_provider();
        let (http, _received, _) = transport(provider.clone(), reply);
        let router = router_for(provider, ModelCapabilities::all(), &http);
        let events = collect(router.stream(ModelRequest::text("qwen-vl", "local-chat", "hi"), CancelToken::new()));
        let failed = events.iter().any(|event| matches!(event, TransportEvent::Failed { error } if error.contains(needle)));
        assert!(failed, "{name}: expected Failed containing {needle:?}, got {events:?}");
        assert!(
            !events.iter().any(|event| matches!(event, TransportEvent::Completed { .. })),
            "{name}: a failed stream must not also complete: {events:?}"
        );
        assert_eq!(http.stats().failed, 1, "{name}: failed counter");
        hostless_shutdown(&http);
    }
}

// ---------------------------------------------------------------------------
// 3. Chat wire fail-closed preflight: typed Unsupported before any lane.
// ---------------------------------------------------------------------------

fn assert_chat_rejected(request: ModelRequest, needle: &str) {
    let provider = chat_provider();
    let err = build_body(&provider, &request).expect_err("build_body must refuse this request");
    assert!(matches!(err, TransportError::Unsupported(_)), "expected typed Unsupported, got {err:?}");
    assert!(err.to_string().contains(needle), "error {err:?} should contain {needle:?}");
    let (http, received, opens) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider, ModelCapabilities::all(), &http);
    let checked = router
        .check_request(&request)
        .expect_err("preflight must refuse this request");
    assert!(checked.contains(needle), "preflight error {checked:?} should contain {needle:?}");
    let events = collect(router.stream(request, CancelToken::new()));
    let error = match events.last() {
        Some(TransportEvent::Failed { error }) => error.clone(),
        other => panic!("expected Failed, got {other:?}"),
    };
    assert!(error.contains(needle), "stream error {error:?} should contain {needle:?}");
    assert_eq!(opens.load(Ordering::SeqCst), 0, "no backend may be opened for a rejected request");
    assert!(received.try_recv().is_err());
    assert_eq!(http.stats().requests, 0);
    hostless_shutdown(&http);
}

#[test]
fn chat_wire_refuses_active_tool_menus_and_tool_choice_in_preflight() {
    let mut tools = ModelRequest::text("qwen-vl", "local-chat", "hi");
    tools.tools = Some(vec![json!({"type": "function", "name": "click", "description": "click", "parameters": {}})]);
    assert_chat_rejected(tools, "does not support tools");

    let mut auto = ModelRequest::text("qwen-vl", "local-chat", "hi");
    auto.tool_choice = Some("auto".into());
    assert_chat_rejected(auto, "tool_choice");

    let mut required = ModelRequest::text("qwen-vl", "local-chat", "hi");
    required.tools = Some(vec![json!({"type": "function", "name": "click", "parameters": {}})]);
    required.tool_choice = Some("required".into());
    assert_chat_rejected(required, "tool_choice");
}

#[test]
fn chat_wire_refuses_tool_and_reasoning_history_in_preflight() {
    let mut call = ModelRequest::text("qwen-vl", "local-chat", "hi");
    call.input.push(json!({"type": "function_call", "call_id": "call_1", "name": "click", "arguments": "{}"}));
    assert_chat_rejected(call, "tool-call");

    let mut result = ModelRequest::text("qwen-vl", "local-chat", "hi");
    result.input.push(json!({"type": "function_call_output", "call_id": "call_1", "output": "{}"}));
    assert_chat_rejected(result, "tool-call");

    let mut search = ModelRequest::text("qwen-vl", "local-chat", "hi");
    search.input.push(json!({"type": "tool_search_call", "call_id": "s1", "execution": "client"}));
    assert_chat_rejected(search, "tool-call");

    let mut reasoning = ModelRequest::text("qwen-vl", "local-chat", "hi");
    reasoning.input.push(json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "hidden"}]}));
    assert_chat_rejected(reasoning, "reasoning");
}

#[test]
fn chat_wire_refuses_media_it_cannot_serialize_in_preflight() {
    let mut unknown_part = ModelRequest::text("qwen-vl", "local-chat", "hi");
    unknown_part.input = vec![json!({"role": "user", "content": [
        {"type": "input_text", "text": "see"},
        {"type": "input_video", "video_url": "https://example.invalid/x.mp4"}
    ]})];
    assert_chat_rejected(unknown_part, "only supports input_text");

    let mut empty_image = ModelRequest::text("qwen-vl", "local-chat", "hi");
    empty_image.input = vec![json!({"role": "user", "content": [{"type": "input_image", "image_url": ""}]})];
    assert_chat_rejected(empty_image, "image_url");

    let mut bad_detail = ModelRequest::text("qwen-vl", "local-chat", "hi");
    bad_detail.input = vec![json!({"role": "user", "content": [{"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "ultra"}]})];
    assert_chat_rejected(bad_detail, "detail auto|low|high");

    let mut assistant_image = ModelRequest::text("qwen-vl", "local-chat", "hi");
    assistant_image.input.push(json!({"role": "assistant", "content": [{"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]}));
    assert_chat_rejected(assistant_image, "only allows input_image and input_audio in user messages");

    let mut remote_audio = ModelRequest::text("qwen-vl", "local-chat", "hi");
    remote_audio.input = vec![json!({"role": "user", "content": [{"type": "input_audio", "audio_url": "https://example.invalid/a.wav"}]})];
    assert_chat_rejected(remote_audio, "input_audio requires a base64 data URL");

    let mut ogg_audio = ModelRequest::text("qwen-vl", "local-chat", "hi");
    ogg_audio.input = vec![json!({"role": "user", "content": [{"type": "input_audio", "audio_url": "data:audio/ogg;base64,UklGRg=="}]})];
    assert_chat_rejected(ogg_audio, "input_audio requires a base64 data URL");

    let mut bad_base64 = ModelRequest::text("qwen-vl", "local-chat", "hi");
    bad_base64.input = vec![json!({"role": "user", "content": [{"type": "input_audio", "audio_url": "data:audio/wav;base64,***"}]})];
    assert_chat_rejected(bad_base64, "input_audio requires a base64 data URL");

    let mut bad_format = ModelRequest::text("qwen-vl", "local-chat", "hi");
    bad_format.input = vec![json!({"role": "user", "content": [{"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "ogg"}}]})];
    assert_chat_rejected(bad_format, "input_audio requires a base64 data URL");

    let mut system_audio = ModelRequest::text("qwen-vl", "local-chat", "hi");
    system_audio.input = vec![json!({"role": "system", "content": [{"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="}]})];
    assert_chat_rejected(system_audio, "only allows input_image and input_audio in user messages");

    let mut bad_role = ModelRequest::text("qwen-vl", "local-chat", "hi");
    bad_role.input.push(json!({"role": "tool", "content": "x"}));
    assert_chat_rejected(bad_role, "only supports system, developer, user and assistant");

    let mut extra_message_field = ModelRequest::text("qwen-vl", "local-chat", "hi");
    extra_message_field.input.push(json!({"role": "user", "content": "hi", "name": "bob"}));
    assert_chat_rejected(extra_message_field, "may carry only role, content");
}

// ---------------------------------------------------------------------------
// 4. Text-only declared capabilities and wire-level refusals.
// ---------------------------------------------------------------------------

fn image_request() -> ModelRequest {
    let mut request = ModelRequest::text("qwen-vl", "local-chat", "look");
    request.input = vec![json!({"role": "user", "content": [
        {"type": "input_text", "text": "look"},
        {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
    ]})];
    request
}

fn audio_request() -> ModelRequest {
    let mut request = ModelRequest::text("qwen-vl", "local-chat", "listen");
    request.input = vec![json!({"role": "user", "content": [
        {"type": "input_text", "text": "listen"},
        {"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="}
    ]})];
    request
}

#[test]
fn text_only_declared_capabilities_reject_image_and_audio_before_any_backend() {
    let provider = chat_provider();
    let (http, received, opens) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider, ModelCapabilities::text_only(), &http);

    // Text-only is still a usable route.
    router.check_request(&ModelRequest::text("qwen-vl", "local-chat", "hi")).expect("text is allowed");
    let events = collect(router.stream(ModelRequest::text("qwen-vl", "local-chat", "hi"), CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    assert!(received.recv_timeout(WAIT).is_ok());

    for (request, modality) in [(image_request(), "image"), (audio_request(), "audio")] {
        let checked = router.check_request(&request).expect_err("text-only route refuses media");
        assert!(checked.contains("declares no image input") || checked.contains("declares no audio input"), "{checked}");
        assert!(checked.contains(modality), "the refusal names {modality}: {checked}");
        let events = collect(router.stream(request, CancelToken::new()));
        let error = match events.last() {
            Some(TransportEvent::Failed { error }) => error.clone(),
            other => panic!("expected Failed for {modality}, got {other:?}"),
        };
        assert!(error.contains("declares no"), "{error}");
        assert_eq!(opens.load(Ordering::SeqCst), 1, "no new HTTP lane for rejected {modality}");
    }
    assert!(received.try_recv().is_err(), "neither media request reached the backend");
    assert_eq!(http.stats().requests, 1);
    hostless_shutdown(&http);
}

#[test]
fn per_modality_capabilities_allow_image_but_still_refuse_audio() {
    let provider = chat_provider();
    let caps = ModelCapabilities { text: true, image: true, video: false, audio: false };
    let (http, received, _) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider, caps, &http);
    let image = image_request();
    router.check_request(&image).expect("image-declared route accepts an image");
    let events = collect(router.stream(image, CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    let _ = received.recv_timeout(WAIT).unwrap();
    let checked = router.check_request(&audio_request()).expect_err("audio is still undeclared");
    assert!(checked.contains("declares no audio input"), "{checked}");
    assert_eq!(http.stats().requests, 1);
    hostless_shutdown(&http);
}

#[test]
fn chat_wire_refuses_non_empty_annotations_and_empty_shapes_in_preflight() {
    let mut non_empty = ModelRequest::text("qwen-vl", "local-chat", "hi");
    non_empty.input.push(json!({"role": "assistant", "content": [
        {"type": "output_text", "text": "cited", "annotations": [{"type": "url_citation", "url": "https://example.invalid/a"}]}
    ]}));
    assert_chat_rejected(non_empty, "no extra fields");

    let mut input_annotations = ModelRequest::text("qwen-vl", "local-chat", "hi");
    input_annotations.input = vec![json!({"role": "user", "content": [
        {"type": "input_text", "text": "hi", "annotations": []}
    ]})];
    assert_chat_rejected(input_annotations, "no extra fields");

    let empty_input = ModelRequest::new("qwen-vl", "local-chat", vec![]);
    assert_chat_rejected(empty_input, "at least one message");

    let mut empty_content = ModelRequest::text("qwen-vl", "local-chat", "hi");
    empty_content.input = vec![json!({"role": "user", "content": []})];
    assert_chat_rejected(empty_content, "non-empty message content");

    // output_text with an empty annotations array is accepted; mapping stays text-only.
    let mut edited_history = ModelRequest::text("qwen-vl", "local-chat", "continue");
    edited_history.input = vec![
        json!({"role": "user", "content": "start"}),
        json!({"role": "assistant", "content": [{"type": "output_text", "text": "previous", "annotations": []}]}),
        json!({"role": "user", "content": "continue"}),
    ];
    let provider = chat_provider();
    let body = build_body(&provider, &edited_history).expect("empty annotations metadata does not block Chat history");
    assert_eq!(body["messages"], json!([
        {"role": "user", "content": "start"},
        {"role": "assistant", "content": "previous"},
        {"role": "user", "content": "continue"}
    ]));
}

// ---------------------------------------------------------------------------
// 4b. Nested modality scanning (the router backstop must see every shape).
// ---------------------------------------------------------------------------

#[test]
fn nested_media_is_refused_on_a_text_only_route_with_zero_inner_calls() {
    let provider = responses_provider();
    let cases: Vec<(&str, Value, &str)> = vec![
        ("function_call_output.output array image", json!({"type":"function_call_output","call_id":"c","output":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]}), "image"),
        ("user content object image", json!({"role":"user","content":{"type":"input_image","image_url":"data:image/png;base64,AAAA"}}), "image"),
        ("custom_tool_call_output.output object audio", json!({"type":"custom_tool_call_output","call_id":"c","output":{"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="}}), "audio"),
        ("computer_call_output.output array image", json!({"type":"computer_call_output","call_id":"c","output":[{"type":"input_text","text":"x"},{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]}), "image"),
        ("chat-shaped image_url nested in output", json!({"type":"function_call_output","call_id":"c","output":[{"type":"image_url","image_url":{"url":"https://example.invalid/a.png"}}]}), "image"),
        ("deeply nested media in object content", json!({"role":"user","content":{"type":"input_text","text":"x","extra":{"parts":[{"nested":[{"kind":"x","type":"input_image","image_url":"data:image/png;base64,AAAA"}]}]}}}), "image"),
        ("computer_call_output.output object computer_screenshot", json!({"type":"computer_call_output","call_id":"c","output":{"type":"computer_screenshot","image_url":"data:image/png;base64,AAAA"}}), "image"),
        ("function_call_output.output array computer_screenshot", json!({"type":"function_call_output","call_id":"c","output":[{"type":"computer_screenshot","image_url":"data:image/png;base64,AAAA"}]}), "image"),
        ("code_interpreter_call.outputs image", json!({"type":"code_interpreter_call","id":"ci_1","status":"completed","outputs":[{"type":"image","url":"data:image/png;base64,AAAA"}]}), "image"),
    ];
    for (name, item, modality) in cases {
        let (http, received, opens) = transport(provider.clone(), simple_stop_sse());
        let router = router_for(provider.clone(), ModelCapabilities::text_only(), &http);
        let mut request = ModelRequest::text("m", "responses-test", "hi");
        request.input.push(item);
        let checked = router.check_request(&request).expect_err("nested media must be refused in preflight");
        let expected = format!("declares no {modality} input");
        assert!(checked.contains(&expected), "{name}: {checked}");
        let events = collect(router.stream(request, CancelToken::new()));
        match events.last() {
            Some(TransportEvent::Failed { error }) => assert!(error.contains(&expected), "{name}: {error}"),
            other => panic!("{name}: expected Failed, got {other:?}"),
        }
        assert_eq!(opens.load(Ordering::SeqCst), 0, "{name}: the inner transport must not be called");
        assert!(received.try_recv().is_err(), "{name}: no request may reach the backend");
        assert_eq!(http.stats().requests, 0);
        hostless_shutdown(&http);
    }
}

#[test]
fn deeply_nested_modality_shapes_are_scanned_iteratively_without_false_positives() {
    let provider = responses_provider();
    let (http, received, opens) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider.clone(), ModelCapabilities::text_only(), &http);
    let mut leaf = json!({"type":"input_image","image_url":"data:image/png;base64,AAAA"});
    for _ in 0..512 { leaf = json!({"layer": [leaf]}); }
    let mut request = ModelRequest::text("m", "responses-test", "hi");
    request.input.push(json!({"role":"user","content":{"wrapped":leaf}}));
    let checked = router.check_request(&request).expect_err("deep nested image is refused");
    assert!(checked.contains("declares no image input"), "{checked}");
    let events = collect(router.stream(request, CancelToken::new()));
    assert!(matches!(events.last(), Some(TransportEvent::Failed { error }) if error.contains("declares no image input")), "{events:?}");
    assert_eq!(opens.load(Ordering::SeqCst), 0);

    // Plain text and ordinary type fields nested just as deeply stay allowed.
    let mut plain = json!({"type":"output_text","text":"just text"});
    for _ in 0..512 { plain = json!({"layer": [plain]}); }
    let mut ok = ModelRequest::text("m", "responses-test", "hi");
    ok.input.push(json!({"type":"function_call_output","call_id":"c","output":plain}));
    ok.input.push(json!({"role":"user","content":"plain"}));
    ok.input.push(json!({"role":"user","content":"with schema","extra":{"tools":[{"type":"function","name":"click","parameters":{"type":"object","properties":{"x":{"type":"string"},"y":{"type":"array","items":{"type":"number"}},"z":{"type":"boolean"}}}}]}}));
    router.check_request(&ok).expect("plain text and non-media type fields are allowed");
    assert_eq!(opens.load(Ordering::SeqCst), 0);
    assert!(received.try_recv().is_err());
    hostless_shutdown(&http);
}

#[test]
fn declared_image_and_audio_capabilities_accept_nested_media() {
    let provider = responses_provider();
    let cases: Vec<(&str, Value)> = vec![
        ("nested image in function output", json!({"type":"function_call_output","call_id":"c","output":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]})),
        ("image in object content", json!({"role":"user","content":{"type":"input_image","image_url":"data:image/png;base64,AAAA"}})),
        ("nested audio in output", json!({"type":"function_call_output","call_id":"c","output":[{"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="}]})),
        ("chat-shaped image nested in computer output", json!({"type":"computer_call_output","call_id":"c","output":[{"type":"image_url","image_url":{"url":"https://example.invalid/a.png"}}]})),
        ("computer_screenshot nested in computer output", json!({"type":"computer_call_output","call_id":"c","output":{"type":"computer_screenshot","image_url":"data:image/png;base64,AAAA"}})),
        ("computer_screenshot nested in function output", json!({"type":"function_call_output","call_id":"c","output":[{"type":"computer_screenshot","image_url":"data:image/png;base64,AAAA"}]})),
        ("code_interpreter_call.outputs image", json!({"type":"code_interpreter_call","id":"ci_1","status":"completed","outputs":[{"type":"image","url":"data:image/png;base64,AAAA"}]})),
    ];
    for (name, item) in cases {
        let (http, received, opens) = transport(provider.clone(), responses_completed_sse());
        let router = router_for(provider.clone(), ModelCapabilities::all(), &http);
        let mut request = ModelRequest::text("m", "responses-test", "hi");
        request.input.push(item);
        router.check_request(&request).unwrap_or_else(|error| panic!("{name}: {error}"));
        let events = collect(router.stream(request, CancelToken::new()));
        assert_eq!(reply_of(&events), "completed", "{name}: {events:?}");
        assert!(received.recv_timeout(WAIT).is_ok(), "{name}: the request reached the transport");
        assert_eq!(opens.load(Ordering::SeqCst), 1, "{name}");
        hostless_shutdown(&http);
    }
}

#[test]
fn a_text_only_route_still_allows_plain_text_and_textual_receipts() {
    let provider = responses_provider();
    let (http, received, opens) = transport(provider.clone(), responses_completed_sse());
    let router = router_for(provider.clone(), ModelCapabilities::text_only(), &http);
    let mut requests = vec![("plain text", ModelRequest::text("m", "responses-test", "hi"))];
    let mut string_receipt = ModelRequest::text("m", "responses-test", "hi");
    string_receipt.input.push(json!({"type":"function_call_output","call_id":"c","output":"tool result: {\"type\":\"input_image\"} is literal text"}));
    requests.push(("string tool receipt mentioning a media type", string_receipt));
    let mut output_text_receipt = ModelRequest::text("m", "responses-test", "hi");
    output_text_receipt.input.push(json!({"type":"function_call_output","call_id":"c","output":[{"type":"output_text","text":"done"}]}));
    requests.push(("content array of output_text receipt", output_text_receipt));
    let mut edited_history = ModelRequest::text("m", "responses-test", "hi");
    edited_history.input.push(json!({"role":"assistant","content":[{"type":"output_text","text":"previous","annotations":[]}]}));
    requests.push(("edited output_text history", edited_history));
    let mut ordinary_types = ModelRequest::text("m", "responses-test", "hi");
    ordinary_types.input.push(json!({"role":"user","content":"hi","extra":{"tools":[{"type":"function","name":"click","parameters":{"type":"object","properties":{"x":{"type":"string"},"y":{"type":"array","items":{"type":"number"}},"z":{"type":"boolean"}}}}]}}));
    requests.push(("ordinary nested type fields", ordinary_types));
    for (name, request) in requests {
        router.check_request(&request).unwrap_or_else(|error| panic!("{name}: {error}"));
    }
    assert_eq!(opens.load(Ordering::SeqCst), 0, "preflight opens nothing");
    let events = collect(router.stream(ModelRequest::text("m", "responses-test", "hi"), CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    assert!(received.recv_timeout(WAIT).is_ok());
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    hostless_shutdown(&http);
}
// ---------------------------------------------------------------------------
// 5. Pluggable custom wire adapter.
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct TextOnlyCustomWire;

impl WireAdapter for TextOnlyCustomWire {
    fn id(&self) -> &str {
        "test-text-only"
    }

    fn validate(&self, _provider: &ProviderConfig, request: &ModelRequest) -> Result<(), TransportError> {
        let has_image = request.input.iter().any(|item| {
            item.get("content")
                .and_then(Value::as_array)
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == "input_image"))
        });
        if has_image {
            return Err(TransportError::Unsupported("custom text-only wire refuses image input"));
        }
        Ok(())
    }

    fn encode<'a>(
        &self,
        request: &WireRequest<'a>,
        images: Option<PreparedImages<'a>>,
    ) -> Result<String, TransportError> {
        assert!(images.is_none(), "a custom wire that does not opt in never receives slots");
        let text = request.input[0]["content"][0]["text"].as_str().unwrap_or_default();
        Ok(json!({"model": request.model, "text": text, "max": request.max_output_tokens}).to_string())
    }

    fn sends_tools(&self, _provider: &ProviderConfig) -> bool {
        false
    }
}

#[test]
fn a_custom_wire_adapter_is_pluggable_and_its_media_refusal_is_preflighted() {
    let provider = ProviderConfig {
        name: "custom-wire".into(),
        endpoint: "http://127.0.0.1:9/custom".into(),
        wire: Wire::custom(Arc::new(TextOnlyCustomWire)),
        ..ProviderConfig::deepseek_official()
    };
    let (http, received, opens) = transport(provider.clone(), simple_stop_sse());
    assert!(!http.supports_shared_dispatch("custom-wire", "m"), "custom wires default to no shared slots");
    assert_eq!(http.sends_tools("custom-wire", "m"), Some(false));
    let router = router_for(provider.clone(), ModelCapabilities::all(), &http);
    assert!(!router.supports_shared_dispatch("custom-wire", "m"));
    assert_eq!(router.sends_tools("custom-wire", "m"), Some(false));

    let mut text = ModelRequest::text("m", "custom-wire", "hello");
    text.max_output = Some(8);
    let body = build_body(&provider, &text).expect("custom wire validates and encodes");
    assert_eq!(body, json!({"model": "m", "text": "hello", "max": 8}));
    router.check_request(&text).expect("custom wire accepts text");
    let events = collect(router.stream(text, CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    let post = received.recv_timeout(WAIT).unwrap();
    assert_eq!(post.url, "http://127.0.0.1:9/custom");
    assert_eq!(post.body.as_str(), body.to_string());
    assert_eq!(opens.load(Ordering::SeqCst), 1);

    let mut image = image_request();
    image.provider = "custom-wire".into();
    image.model = "m".into();
    let checked = router.check_request(&image).expect_err("custom wire refuses image input");
    assert!(checked.contains("custom text-only wire refuses image input"), "{checked}");
    let events = collect(router.stream(image, CancelToken::new()));
    let _ = match events.last() {
        Some(TransportEvent::Failed { error }) => error.contains("custom text-only wire refuses image input"),
        _ => false,
    };
    assert!(matches!(events.last(), Some(TransportEvent::Failed { error }) if error.contains("custom text-only wire refuses image input")));
    assert_eq!(opens.load(Ordering::SeqCst), 1, "the rejected image never opened another backend");
    assert!(received.try_recv().is_err());
    hostless_shutdown(&http);
}

// ---------------------------------------------------------------------------
// 6. Wire selection is visible on ProviderConfig presets and transport hooks.
// ---------------------------------------------------------------------------

#[test]
fn preset_wires_and_shared_slot_and_tool_hooks_are_declared_truthfully() {
    let official = ProviderConfig::deepseek_official();
    let amr = ProviderConfig::opendesign_amr();
    assert!(official.wire.is_responses());
    assert!(amr.wire.is_responses());
    assert_eq!(official.wire, Wire::responses(), "preset equality keeps working");
    assert_eq!(Wire::from_id(RESPONSES_WIRE_ID).unwrap(), Wire::responses());
    assert_eq!(Wire::from_id(CHAT_COMPLETIONS_WIRE_ID).unwrap(), Wire::chat_completions());
    assert!(Wire::from_id("not-a-wire").is_none());
    assert_eq!(CHAT_COMPLETIONS_WIRE_ID, "chat-completions");

    let (responses_transport, _, _) = transport(responses_provider(), simple_stop_sse());
    assert!(responses_transport.supports_shared_dispatch("responses-test", "m"));
    assert_eq!(responses_transport.sends_tools("responses-test", "m"), Some(true));

    let (chat_transport, _, _) = transport(chat_provider(), simple_stop_sse());
    assert!(!chat_transport.supports_shared_dispatch("local-chat", "qwen-vl"));
    assert_eq!(chat_transport.sends_tools("local-chat", "qwen-vl"), Some(false));
    assert_eq!(chat_transport.sends_tools("someone-else", "qwen-vl"), None);
    let router = router_for(chat_provider(), ModelCapabilities::all(), &chat_transport);
    assert!(!router.supports_shared_dispatch("local-chat", "qwen-vl"));
    assert_eq!(router.sends_tools("local-chat", "qwen-vl"), Some(false));
    hostless_shutdown(&responses_transport);
    hostless_shutdown(&chat_transport);
}

// ---------------------------------------------------------------------------
// 7. HostConfig: a local OpenAI-compatible Chat endpoint is configurable.
// ---------------------------------------------------------------------------

#[test]
fn host_config_accepts_a_local_chat_completions_wire_and_reports_unknown_wires() {
    let (_, resolved) = HostConfig::check(
        r#"{
            "device": {"url": "page.html"},
            "model": {
                "kind": "http", "provider": "local-vllm", "wire": "chat-completions",
                "base_url": "http://127.0.0.1:9/v1/chat/completions",
                "model": "qwen-vl", "key_env": "HRT_OFFLINE_FIXTURE"
            }
        }"#,
        NOW,
    )
    .expect("a loopback Chat Completions endpoint is valid configuration");
    let Some(ResolvedModel::Http { provider, model, .. }) = resolved.model else {
        panic!("expected an HTTP model");
    };
    assert_eq!(provider.name, "local-vllm");
    assert_eq!(provider.wire, Wire::chat_completions());
    assert_eq!(provider.endpoint, "http://127.0.0.1:9/v1/chat/completions");
    assert_eq!(model, "qwen-vl");

    let (_, default_resolved) = HostConfig::check(
        r#"{
            "device": {"url": "page.html"},
            "model": {
                "kind": "http", "provider": "deepseek-official",
                "model": "deepseek-flash", "key_env": "HRT_OFFLINE_FIXTURE"
            }
        }"#,
        NOW,
    )
    .unwrap();
    let Some(ResolvedModel::Http { provider, .. }) = default_resolved.model else {
        panic!("expected an HTTP preset");
    };
    assert!(provider.wire.is_responses(), "omitting model.wire keeps the Responses preset");

    let errors = HostConfig::check(
        r#"{
            "device": {"url": "page.html"},
            "model": {
                "kind": "http", "provider": "deepseek-official", "wire": "grpc",
                "model": "deepseek-flash", "key_env": "HRT_OFFLINE_FIXTURE"
            }
        }"#,
        NOW,
    )
    .expect_err("an unknown wire name is refused");
    assert!(errors.iter().any(|error| error.path == "model.wire" && error.message.contains("unknown wire")), "{errors:?}");
}

// ---------------------------------------------------------------------------
// 8. Real Trigger -> Host assembly -> Chat wire -> offline HTTP backend.
// ---------------------------------------------------------------------------

fn prepared_image(url: &str, label: &str) -> PreparedImage {
    PreparedImage {
        url: url.into(),
        width: 32,
        height: 32,
        captured_us: NOW,
        pinned: false,
        annotations: vec![Annotation {
            kind: "overlay".into(),
            label: label.into(),
            bbox: None,
            clickable: false,
        }],
    }
}

fn drive_until(host: &mut Host, ready: impl Fn(&Host) -> bool) {
    let deadline = std::time::Instant::now() + WAIT;
    let stop = host.stop_handle();
    while !ready(host) {
        let seen = stop.generation();
        host.step(NOW);
        if ready(host) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "host did not settle");
        stop.wait(Some(Duration::from_millis(2)), seen);
    }
}

#[test]
fn a_real_trigger_sends_a_chat_completions_image_request_through_the_offline_http_backend() {
    let (mut config, resolved) = HostConfig::check(
        r#"{
            "device": {"url": "page.html"},
            "model": {
                "kind": "http", "provider": "local-vllm", "wire": "chat-completions",
                "base_url": "http://127.0.0.1:9/v1/chat/completions",
                "model": "qwen-vl", "key_env": "HRT_OFFLINE_FIXTURE"
            }
        }"#,
        NOW,
    )
    .unwrap();
    let Some(ResolvedModel::Http { provider, model, .. }) = resolved.model else {
        panic!("expected an HTTP model");
    };
    let reply = sse(
        &[
            chunk(json!({"role": "assistant", "content": ""}), None),
            chunk(json!({}), Some("stop")),
            usage_chunk(),
        ],
        true,
    );
    let (http, received, opens) = transport(provider.clone(), reply);
    let router = ModelRouter::new(vec![ModelRoute::new(provider, ModelCapabilities::all(), Arc::new(http.clone()))]);
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(router));
    deps.clock = Arc::new(ManualClock::new(NOW));
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive_until(&mut host, |h| h.scene().observed);
    let trigger = perf::model_trigger(
        None,
        "screen",
        Protocol::Compact,
        &model,
        vec![perf::latest_feed(0)],
        1,
        "look",
    );
    // Compact/Symbols carry an inert catalog with tool_choice "none"; the
    // Chat wire accepts that shape and omits tools. Functions would be an
    // active menu and is refused in preflight (covered above).
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .expect("trigger registers");
    let image_url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    host.staged_for_mut(handle)
        .unwrap()
        .install(perf::staged_block(vec![prepared_image(image_url, "sample overlay")], NOW));
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "screen".into() }, NOW), 1);
    drive_until(&mut host, |h| h.rounds().is_empty() && h.llm_rounds().is_empty());

    let post = received.recv_timeout(WAIT).expect("the Trigger reached the offline HTTP backend");
    assert_eq!(post.url, "http://127.0.0.1:9/v1/chat/completions");
    assert_eq!(post.authorization, "Bearer offline-fixture-key");
    let body: Value = serde_json::from_str(&post.body).expect("the HTTP body is JSON");
    assert_eq!(body["model"], "qwen-vl");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert!(body.get("input").is_none(), "the host Responses input was converted, not passed through");
    assert!(body.get("tools").is_none(), "no active tool menu may be transmitted on the Chat wire");
    assert!(body.get("tool_choice").is_none());
    let messages = body["messages"].as_array().expect("chat messages");
    assert!(messages.len() >= 2, "{body}");
    assert_eq!(messages[0]["role"], "system", "Compact protocol instructions become the leading system message");
    assert!(messages[0]["content"].as_str().is_some_and(|text| text.contains("Actions first")));
    let user = messages.iter().rev().find(|message| message["role"] == "user").expect("a user message");
    let parts = user["content"].as_array().expect("multimodal user content parts");
    let image = parts.iter().find(|part| part["type"] == "image_url").expect("image_url part");
    assert_eq!(image["image_url"]["url"], image_url);
    assert!(parts.iter().any(|part| part["type"] == "text" && part["text"].as_str().is_some_and(|text| text.contains("look"))), "{parts:?}");

    let events = host.bus().snapshot(0);
    let aborted: Vec<_> = events.iter().filter(|event| event.kind == hyperreactor_kernel::obs::EventKind::RoundAborted).collect();
    assert!(aborted.is_empty(), "the round must not abort: {:?}", aborted.iter().map(|event| event.data.clone()).collect::<Vec<_>>());
    assert_eq!(
        events.iter().filter(|event| event.kind == hyperreactor_kernel::obs::EventKind::RoundCommitted && event.trigger == Some(handle)).count(),
        1
    );
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    assert_eq!(http.stats().completed, 1);
    assert!(http.wait_quiescent(WAIT));
    assert!(received.try_recv().is_err(), "exactly one model request");
    host.shutdown();
}

#[test]
fn a_real_functions_trigger_with_an_active_tool_menu_is_refused_before_chat_http() {
    let (mut config, resolved) = HostConfig::check(
        r#"{
            "device": {"url": "page.html"},
            "model": {
                "kind": "http", "provider": "local-vllm", "wire": "chat-completions",
                "base_url": "http://127.0.0.1:9/v1/chat/completions",
                "model": "qwen-vl", "key_env": "HRT_OFFLINE_FIXTURE"
            }
        }"#,
        NOW,
    )
    .unwrap();
    let Some(ResolvedModel::Http { provider, model, .. }) = resolved.model else {
        panic!("expected an HTTP model");
    };
    let (http, received, opens) = transport(provider.clone(), simple_stop_sse());
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(http.clone()));
    deps.clock = Arc::new(ManualClock::new(NOW));
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive_until(&mut host, |h| h.scene().observed);
    let trigger = perf::model_trigger(None, "screen", Protocol::Functions, &model, vec![], 1, "look");
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .expect("trigger registers");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "screen".into() }, NOW), 1);
    drive_until(&mut host, |h| h.rounds().is_empty() && h.llm_rounds().is_empty());
    let events = host.bus().snapshot(0);
    let aborted: Vec<_> = events.iter().filter(|event| event.kind == hyperreactor_kernel::obs::EventKind::RoundAborted).collect();
    assert_eq!(aborted.len(), 1, "the Functions round is aborted explicitly: {events:?}");
    let reason = aborted[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("does not support tools"), "the abort reason names the unsupported wire: {reason}");
    assert_eq!(opens.load(Ordering::SeqCst), 0, "no HTTP lane is created for the refused tool request");
    assert!(received.try_recv().is_err());
    assert_eq!(http.stats().requests, 0);
    let _ = handle;
    host.shutdown();
}
