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
        CancelToken, HttpBackend, HttpFailure, HttpRequest, HttpTransport, MapStatus, ModelCapabilities, ModelRequest,
        ModelRoute, ModelRouter, ModelTransport, ProviderConfig, SseFrame, TransportError, TransportEvent, Wire, WireAdapter, WireRequest,
        PreparedImages, build_body, testing::collect,
        wire::{CHAT_COMPLETIONS_WIRE_ID, ChatStreamMapper, RESPONSES_WIRE_ID},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::{Cursor, Read},
    sync::{
        Arc, Mutex,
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

/// Recording offline backend whose queued replies are consumed per request.
struct ScriptedReplies {
    posts: mpsc::Sender<HttpRequest>,
    replies: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl HttpBackend for ScriptedReplies {
    fn open(&self, request: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        self.posts.send(request.clone()).expect("test receiver alive");
        let reply = self
            .replies
            .lock()
            .expect("replies lock")
            .pop_front()
            .expect("a scripted reply for each request");
        Ok(Box::new(Cursor::new(reply)))
    }

    fn direct_connect_us(&self) -> Option<u64> {
        Some(11)
    }

    fn interrupt(&self) {}
}

fn scripted_transport(
    provider: ProviderConfig,
    replies: Vec<Vec<u8>>,
) -> (HttpTransport, mpsc::Receiver<HttpRequest>, Arc<AtomicUsize>) {
    let (posts, received) = mpsc::channel();
    let opens = Arc::new(AtomicUsize::new(0));
    let counter = opens.clone();
    let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
    let http = HttpTransport::with_backend(
        provider,
        "offline-fixture-key",
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::new(ScriptedReplies { posts: posts.clone(), replies: replies.clone() })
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
    assert!(body.get("tools").is_none(), "the Chat wire never transmits an inert tool_choice=none catalog");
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
            "finish_reason=tool_calls without a tool call delta is invalid",
            sse(&[chunk(json!({}), Some("tool_calls"))], true),
            "without any tool call delta",
        ),
        (
            "a legacy function_call finish_reason is still refused",
            sse(&[chunk(json!({}), Some("function_call"))], true),
            "legacy function_call finish_reason",
        ),
        (
            "a legacy function_call delta is still refused",
            sse(&[chunk(json!({"role": "assistant", "function_call": {"name": "click", "arguments": "{}"}}), None)], true),
            "legacy function_call deltas",
        ),
        (
            "EOF after a tool call delta but before finish_reason is an incomplete stream, not a completed call",
            sse(
                &[
                    chunk(json!({"role": "assistant"}), None),
                    chunk(json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{}"}}]}), None),
                ],
                false,
            ),
            "incomplete stream",
        ),
        (
            "[DONE] after a tool call delta but before finish_reason is invalid",
            sse(
                &[
                    chunk(json!({"role": "assistant"}), None),
                    chunk(json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{}"}}]}), None),
                ],
                true,
            ),
            "without finish_reason",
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
fn chat_wire_maps_function_tools_and_tool_choice_into_chat_shape() {
    let provider = chat_provider();
    let click = json!({
        "type": "function",
        "name": "click",
        "description": "Click a point.",
        "parameters": {
            "type": "object",
            "properties": {"x": {"type": "integer"}},
            "required": ["x"],
            "additionalProperties": false
        },
        "strict": true
    });
    let tg = json!({"type": "function", "name": "tg"});
    let expected_tools = json!([
        {
            "type": "function",
            "function": {
                "name": "click",
                "description": "Click a point.",
                "parameters": {
                    "type": "object",
                    "properties": {"x": {"type": "integer"}},
                    "required": ["x"],
                    "additionalProperties": false
                },
                "strict": true
            }
        },
        {"type": "function", "function": {"name": "tg"}}
    ]);

    let mut request = ModelRequest::text("qwen-vl", "local-chat", "do it");
    request.tools = Some(vec![click.clone(), tg.clone()]);
    let body = build_body(&provider, &request).expect("an active function menu is encoded");
    assert_eq!(body["tools"], expected_tools);
    assert!(body.get("tool_choice").is_none(), "an absent choice stays absent: {body}");

    for choice in ["auto", "required"] {
        request.tool_choice = Some(choice.into());
        let body = build_body(&provider, &request).expect("auto and required are passed through");
        assert_eq!(body["tool_choice"], choice);
        assert_eq!(body["tools"], expected_tools);
    }
    request.tool_choice = Some("auto".into());
    let built = build_body(&provider, &request).unwrap();
    let built_bytes = serde_json::to_string(&built).unwrap();
    let (http, received, _) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider, ModelCapabilities::all(), &http);
    router.check_request(&request).expect("preflight accepts a Chat function menu");
    let events = collect(router.stream(request, CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    let post = received.recv_timeout(WAIT).unwrap();
    assert_eq!(post.body.as_str(), built_bytes, "HTTP bytes equal build_body JSON text");
    hostless_shutdown(&http);
}

#[test]
fn chat_wire_tool_choice_none_omits_even_a_well_formed_function_menu() {
    let provider = chat_provider();
    let mut request = ModelRequest::text("qwen-vl", "local-chat", "hello");
    request.tools = Some(vec![json!({"type": "function", "name": "click", "description": "Click", "parameters": {"type": "object"}})]);
    request.tool_choice = Some("none".into());
    let body = build_body(&provider, &request).expect("tool_choice none keeps the catalog inert");
    assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
    assert_eq!(body["messages"], json!([{"role": "user", "content": "hello"}]));
}

#[test]
fn chat_wire_refuses_unsupported_tools_and_tool_choices_before_http() {
    let cases: Vec<(&str, Value, &str)> = vec![
        ("custom tool", json!({"type": "custom", "name": "x"}), "only supports function tool"),
        ("tool_search", json!({"type": "tool_search", "execution": "client"}), "only supports function tool"),
        ("web_search", json!({"type": "web_search"}), "only supports function tool"),
        ("computer", json!({"type": "computer_use_preview"}), "only supports function tool"),
        ("missing type", json!({"name": "click", "parameters": {}}), "only supports function tool"),
        ("numeric type", json!({"type": 7, "name": "click"}), "only supports function tool"),
        ("missing name", json!({"type": "function", "parameters": {}}), "non-empty name"),
        ("empty name", json!({"type": "function", "name": ""}), "non-empty name"),
        ("unknown field", json!({"type": "function", "name": "click", "extra": 1}), "may carry only type, name, description, parameters and strict"),
        ("bad description type", json!({"type": "function", "name": "click", "description": 5}), "may carry only"),
        ("array parameters", json!({"type": "function", "name": "click", "parameters": []}), "may carry only"),
        ("bad strict type", json!({"type": "function", "name": "click", "strict": "yes"}), "may carry only"),
        ("non-object tool", json!("click"), "only supports function tool"),
    ];
    for (name, tool, needle) in cases {
        let mut request = ModelRequest::text("qwen-vl", "local-chat", "hi");
        request.tools = Some(vec![tool]);
        assert_chat_rejected(request, needle);
        let _ = name;
    }

    for choice in ["any", "foo", ""] {
        let mut request = ModelRequest::text("qwen-vl", "local-chat", "hi");
        request.tools = Some(vec![json!({"type": "function", "name": "click"})]);
        request.tool_choice = Some(choice.into());
        assert_chat_rejected(request, "tool_choice must be auto, required or none");
    }
    for choice in ["auto", "required"] {
        let mut request = ModelRequest::text("qwen-vl", "local-chat", "hi");
        request.tool_choice = Some(choice.into());
        assert_chat_rejected(request, "requires a non-empty function tool menu");
    }
    let mut empty = ModelRequest::text("qwen-vl", "local-chat", "hi");
    empty.tools = Some(Vec::new());
    let body = build_body(&chat_provider(), &empty).expect("an empty menu is omitted");
    assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
}

#[test]
fn chat_wire_maps_parallel_function_calls_and_results_into_chat_history() {
    let provider = chat_provider();
    let mut request = ModelRequest::text("qwen-vl", "local-chat", "look");
    request.input = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "look"}]}),
        json!({"role": "assistant", "content": [{"type": "output_text", "text": "Checking."}]}),
        json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "click", "arguments": "{\"x\":10,\"y\":20}", "status": "completed"}),
        json!({"type": "function_call", "call_id": "call_2", "name": "wait", "arguments": "{\"ms\":5}"}),
        json!({"type": "function_call_output", "call_id": "call_2", "output": "{\"status\":\"applied\"}"}),
        json!({"type": "function_call_output", "call_id": "call_1", "output": "{\"status\":\"applied\"}"}),
        json!({"role": "user", "content": "continue"}),
    ];
    let body = build_body(&provider, &request).expect("function tool history maps");
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": "look"},
            {
                "role": "assistant",
                "content": "Checking.",
                "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{\"x\":10,\"y\":20}"}},
                    {"id": "call_2", "type": "function", "function": {"name": "wait", "arguments": "{\"ms\":5}"}}
                ]
            },
            {"role": "tool", "tool_call_id": "call_2", "content": "{\"status\":\"applied\"}"},
            {"role": "tool", "tool_call_id": "call_1", "content": "{\"status\":\"applied\"}"},
            {"role": "user", "content": "continue"}
        ])
    );
    let built_bytes = serde_json::to_string(&body).unwrap();
    let (http, received, _) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider, ModelCapabilities::all(), &http);
    router.check_request(&request).expect("preflight accepts mapped history");
    let events = collect(router.stream(request, CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    let post = received.recv_timeout(WAIT).unwrap();
    assert_eq!(post.body.as_str(), built_bytes, "HTTP bytes equal build_body JSON text");
    hostless_shutdown(&http);
}

#[test]
fn chat_wire_maps_history_without_leading_text_and_merges_late_assistant_text() {
    let provider = chat_provider();
    let mut request = ModelRequest::text("qwen-vl", "local-chat", "go");
    request.input = vec![
        json!({"role": "user", "content": "go"}),
        json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"}),
        json!({"role": "assistant", "content": [{"type": "output_text", "text": "after"}]}),
        json!({"type": "function_call_output", "call_id": "c1", "output": "ok"}),
        json!({"type": "function_call", "call_id": "c2", "name": "tg", "arguments": "{\"cmd\":\"list\"}"}),
        json!({"type": "function_call_output", "call_id": "c2", "output": "[]"}),
    ];
    let body = build_body(&provider, &request).expect("host-style function history maps");
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": "go"},
            {
                "role": "assistant",
                "content": "after",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "click", "arguments": "{}"}}]
            },
            {"role": "tool", "tool_call_id": "c1", "content": "ok"},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{"id": "c2", "type": "function", "function": {"name": "tg", "arguments": "{\"cmd\":\"list\"}"}}]
            },
            {"role": "tool", "tool_call_id": "c2", "content": "[]"}
        ])
    );
}

#[test]
fn chat_wire_keeps_complete_sequential_call_groups_in_order() {
    let provider = chat_provider();
    let mut request = ModelRequest::text("qwen-vl", "local-chat", "go");
    request.input = vec![
        json!({"role": "user", "content": "go"}),
        json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"}),
        json!({"type": "function_call_output", "call_id": "c1", "output": "one"}),
        json!({"type": "function_call", "call_id": "c2", "name": "wait", "arguments": "{\"ms\":1}"}),
        json!({"type": "function_call_output", "call_id": "c2", "output": "two"}),
    ];
    let body = build_body(&provider, &request).expect("complete sequential groups are valid");
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "click", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "one"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "c2", "type": "function", "function": {"name": "wait", "arguments": "{\"ms\":1}"}}]},
            {"role": "tool", "tool_call_id": "c2", "content": "two"}
        ])
    );
}

#[test]
fn chat_wire_refuses_malformed_function_history_and_unsupported_history_kinds() {
    let cases: Vec<(&str, Vec<Value>, &str)> = vec![
        ("orphan function_call_output", vec![json!({"type": "function_call_output", "call_id": "c1", "output": "ok"})], "must pair"),
        ("unclosed function_call", vec![json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"})], "must pair"),
        ("duplicate call id", vec![json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"}), json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"}), json!({"type": "function_call_output", "call_id": "c1", "output": "ok"})], "must pair"),
        ("new function_call after a partial parallel result", vec![
            json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"}),
            json!({"type": "function_call", "call_id": "c2", "name": "wait", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "ok1"}),
            json!({"type": "function_call", "call_id": "c3", "name": "tg", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "c2", "output": "ok2"}),
            json!({"type": "function_call_output", "call_id": "c3", "output": "ok3"}),
        ], "must pair"),
        ("assistant text after a partial parallel result", vec![
            json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"}),
            json!({"type": "function_call", "call_id": "c2", "name": "wait", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "ok1"}),
            json!({"role": "assistant", "content": [{"type": "output_text", "text": "late"}]}),
            json!({"type": "function_call_output", "call_id": "c2", "output": "ok2"}),
        ], "must pair"),
        ("message while a call is open", vec![json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"}), json!({"role": "user", "content": "interrupt"})], "must pair"),
        ("duplicate result", vec![json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}"}), json!({"type": "function_call_output", "call_id": "c1", "output": "ok"}), json!({"type": "function_call_output", "call_id": "c1", "output": "ok"})], "must pair"),
        ("call missing name", vec![json!({"type": "function_call", "call_id": "c1", "arguments": "{}"})], "function_call history requires"),
        ("call missing arguments", vec![json!({"type": "function_call", "call_id": "c1", "name": "click"})], "function_call history requires"),
        ("call non-string arguments", vec![json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": {"x": 1}})], "function_call history requires"),
        ("call empty call_id", vec![json!({"type": "function_call", "call_id": "", "name": "click", "arguments": "{}"})], "function_call history requires"),
        ("call unknown field", vec![json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}", "extra": true})], "function_call history requires"),
        ("call incomplete status", vec![json!({"type": "function_call", "call_id": "c1", "name": "click", "arguments": "{}", "status": "in_progress"})], "function_call history requires"),
        ("call non-string id", vec![json!({"type": "function_call", "id": 5, "call_id": "c1", "name": "click", "arguments": "{}"})], "function_call history requires"),
        ("output missing call_id", vec![json!({"type": "function_call_output", "output": "ok"})], "function_call_output history requires"),
        ("output array", vec![json!({"type": "function_call_output", "call_id": "c1", "output": [{"type": "output_text", "text": "ok"}]})], "function_call_output history requires"),
        ("output missing value", vec![json!({"type": "function_call_output", "call_id": "c1"})], "function_call_output history requires"),
        ("output unknown field", vec![json!({"type": "function_call_output", "call_id": "c1", "output": "ok", "extra": 1})], "function_call_output history requires"),
    ];
    for (name, items, needle) in cases {
        let mut request = ModelRequest::text("qwen-vl", "local-chat", "hi");
        request.input.extend(items);
        assert_chat_rejected(request, needle);
        let _ = name;
    }

    let unsupported: Vec<(&str, Value, &str)> = vec![
        ("custom_tool_call", json!({"type": "custom_tool_call", "call_id": "c1", "name": "x"}), "tool-call"),
        ("custom_tool_call_output", json!({"type": "custom_tool_call_output", "call_id": "c1", "output": "ok"}), "tool-call"),
        ("tool_search_call", json!({"type": "tool_search_call", "call_id": "s1", "execution": "client"}), "tool-call"),
        ("tool_search_output", json!({"type": "tool_search_output", "call_id": "s1", "tools": []}), "tool-call"),
        ("reasoning", json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "hidden"}]}), "reasoning"),
    ];
    for (name, item, needle) in unsupported {
        let mut request = ModelRequest::text("qwen-vl", "local-chat", "hi");
        request.input.push(item);
        assert_chat_rejected(request, needle);
        let _ = name;
    }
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
    assert_eq!(chat_transport.sends_tools("local-chat", "qwen-vl"), Some(true));
    assert_eq!(chat_transport.sends_tools("someone-else", "qwen-vl"), None);
    let router = router_for(chat_provider(), ModelCapabilities::all(), &chat_transport);
    assert!(!router.supports_shared_dispatch("local-chat", "qwen-vl"));
    assert_eq!(router.sends_tools("local-chat", "qwen-vl"), Some(true));
    let disabled_chat = ProviderConfig { send_tools: false, ..chat_provider() };
    let (disabled_transport, _, _) = transport(disabled_chat.clone(), simple_stop_sse());
    assert_eq!(disabled_transport.sends_tools("local-chat", "qwen-vl"), Some(false));
    let disabled_router = router_for(disabled_chat, ModelCapabilities::all(), &disabled_transport);
    assert_eq!(disabled_router.sends_tools("local-chat", "qwen-vl"), Some(false));
    hostless_shutdown(&disabled_transport);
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
fn a_real_host_functions_round_drives_chat_tool_calls_executes_click_and_replays_history_as_chat() {
    use hyperreactor_kernel::{
        adapter::ActOp,
        security::{Mode, Policy, Rule},
    };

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
    let tool_reply = sse(
        &[
            chunk(json!({"role": "assistant", "content": "I will click."}), None),
            chunk(json!({"tool_calls": [{"index": 0, "id": "call_click_1", "type": "function", "function": {"name": "click", "arguments": "{\"x\":10,"}}]}), None),
            chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"y\":20}"}}]}), None),
            chunk(json!({}), Some("tool_calls")),
            usage_chunk(),
        ],
        true,
    );
    let final_reply = sse(
        &[
            chunk(json!({"role": "assistant", "content": ""}), None),
            chunk(json!({}), Some("stop")),
        ],
        true,
    );
    let (http, received, opens) = scripted_transport(provider.clone(), vec![tool_reply, final_reply]);
    let router = ModelRouter::new(vec![ModelRoute::new(provider.clone(), ModelCapabilities::all(), Arc::new(http.clone()))]);
    let device = Arc::new(RecordingDevice::default());
    let mut deps = HostDeps::new(device.clone());
    deps.model = Some(Arc::new(router));
    deps.clock = Arc::new(ManualClock::new(NOW));
    config.tools.enabled = false;
    let mut policy = Policy::default();
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        policy.set(rule, Mode::Off);
    }
    config.security.policy = policy;
    let mut host = Host::new(config, deps);
    drive_until(&mut host, |h| h.scene().observed);
    let mut trigger = perf::model_trigger(None, "screen", Protocol::Functions, &model, vec![], 1, "look");
    trigger.context.follow = true;
    trigger.limits.max_fires = Some(2);
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .expect("trigger registers");

    let settle = |host: &mut Host, now: u64| {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            host.step(now);
            if host.rounds().is_empty() && host.llm_rounds().is_empty() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "host did not settle at {now}");
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    assert_eq!(host.deliver(Event::ExternalChannel { channel: "screen".into() }, NOW), 1);
    settle(&mut host, NOW);
    let first = received.recv_timeout(WAIT).expect("first Chat request");

    // 1. The first Chat request carries the function catalog in Chat shape.
    let first_body: Value = serde_json::from_str(&first.body).expect("JSON first request");
    assert_eq!(first_body["model"], "qwen-vl");
    let first_tools = first_body["tools"].as_array().expect("Chat function tools");
    let click_tool = first_tools
        .iter()
        .find(|tool| tool["function"]["name"] == "click")
        .expect("the click tool is advertised");
    assert_eq!(click_tool["type"], "function");
    assert!(click_tool["function"]["description"].is_string());
    assert_eq!(click_tool["function"]["parameters"]["type"], "object");
    assert!(first_tools.iter().all(|tool| tool["type"] == "function" && tool["function"]["name"].is_string()));
    assert!(first_body.get("input").is_none(), "Responses input must not leak");
    assert!(first_body.get("tool_choice").is_none());

    // 2. The streamed tool call was consumed and the click reached the device.
    let acts = device.acts();
    assert_eq!(acts.len(), 1, "one click reached the device: {acts:?}");
    assert_eq!(acts[0].op, ActOp::Click);
    let at = acts[0].at.expect("the click has a point");
    assert_eq!((at.x, at.y), (10.0, 20.0), "the streamed JSON arguments reached the device");
    let settled = host.bus().snapshot(0);
    assert_eq!(
        settled.iter().filter(|event| event.kind == hyperreactor_kernel::obs::EventKind::RoundCommitted && event.trigger == Some(handle)).count(),
        1,
        "the first Functions round committed"
    );

    // 3. The tool result is committed; a second round replays it as Chat history.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "screen".into() }, NOW + 1), 1);
    settle(&mut host, NOW + 1);
    let second = received.recv_timeout(WAIT).expect("second Chat request after the tool result");
    let second_body: Value = serde_json::from_str(&second.body).expect("JSON second request");
    let messages = second_body["messages"].as_array().expect("Chat messages");
    let call_message = messages
        .iter()
        .find(|message| {
            message["role"] == "assistant"
                && message["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| calls.iter().any(|call| call["id"] == "call_click_1"))
        })
        .expect("assistant.tool_calls in the next Chat history");
    let call = call_message["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|call| call["id"] == "call_click_1")
        .unwrap();
    assert_eq!(call["type"], "function");
    assert_eq!(call["function"]["name"], "click");
    assert_eq!(call["function"]["arguments"], "{\"x\":10,\"y\":20}");
    assert_eq!(call_message["content"], "I will click.");
    let result = messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "call_click_1")
        .expect("role:tool result message with its call id");
    let receipt: Value = serde_json::from_str(result["content"].as_str().expect("string tool output")).expect("JSON receipt");
    assert_eq!(receipt["status"], "applied");
    assert!(second_body["tools"].as_array().is_some_and(|tools| !tools.is_empty()), "tools stay on the second request");

    // 4. Both rounds committed cleanly and exactly two offline HTTP requests ran.
    let events = host.bus().snapshot(0);
    let aborted: Vec<_> = events.iter().filter(|event| event.kind == hyperreactor_kernel::obs::EventKind::RoundAborted).collect();
    assert!(aborted.is_empty(), "no round aborted: {:?}", aborted.iter().map(|event| event.data.clone()).collect::<Vec<_>>());
    assert_eq!(
        events.iter().filter(|event| event.kind == hyperreactor_kernel::obs::EventKind::RoundCommitted).count(),
        2,
        "exactly the two model rounds committed"
    );
    assert_eq!(http.stats().requests, 2);
    assert_eq!(http.stats().completed, 2);
    assert_eq!(opens.load(Ordering::SeqCst), 1, "one offline lane serves both requests");
    assert!(http.wait_quiescent(WAIT));
    assert!(received.try_recv().is_err(), "exactly two model requests");
    host.shutdown();
}

// ---------------------------------------------------------------------------
// 9. ChatStreamMapper: streaming tool calls (direct decoder matrix).
// ---------------------------------------------------------------------------

fn stream_frame(delta: Value, finish: Option<&str>) -> SseFrame {
    SseFrame { event: "message".into(), data: chunk(delta, finish), id: None }
}

fn done_stream_frame() -> SseFrame {
    SseFrame { event: "message".into(), data: "[DONE]".into(), id: None }
}

#[test]
fn chat_stream_mapper_aggregates_parallel_split_tool_calls_with_text_and_usage() {
    let mut mapper = ChatStreamMapper::new();
    let mut events = Vec::new();
    let frames = [
        stream_frame(
            json!({"role": "assistant", "content": "Let me check.", "tool_calls": [
                {"index": 0, "id": "call_a", "type": "function", "function": {"name": "click", "arguments": r#"{"x":"#}}
            ]}),
            None,
        ),
        stream_frame(
            json!({"tool_calls": [
                {"index": 1, "id": "call_b", "type": "function", "function": {"name": "wait", "arguments": r#"{"ms":1}"#}},
                {"index": 0, "function": {"arguments": "10}"}}
            ]}),
            None,
        ),
        stream_frame(json!({"tool_calls": [{"index": 2, "function": {"name": "click", "arguments": r#"{"t":"#}}]}), None),
        stream_frame(
            json!({"tool_calls": [
                {"index": 2, "id": "call_c", "type": "function"},
                {"index": 2, "function": {"name": "click", "arguments": "1}"}}
            ]}),
            None,
        ),
        stream_frame(json!({}), Some("tool_calls")),
        SseFrame { event: "message".into(), data: usage_chunk(), id: None },
        done_stream_frame(),
    ];
    for (index, frame) in frames.iter().enumerate() {
        let expected = if index == frames.len() - 1 { MapStatus::Terminal } else { MapStatus::Event };
        assert_eq!(mapper.map(frame, &mut events), expected, "frame {index}");
    }
    let expected_usage = json!({
        "prompt_tokens": 7, "completion_tokens": 2, "total_tokens": 9,
        "input_tokens": 7, "output_tokens": 2,
        "prompt_tokens_details": {"cached_tokens": 5}
    });
    assert_eq!(
        events,
        vec![
            TransportEvent::TextDelta("Let me check.".to_owned()),
            TransportEvent::FunctionArgsDelta { call_id: "call_a".into(), delta: r#"{"x":"#.into() },
            TransportEvent::FunctionArgsDelta { call_id: "call_b".into(), delta: r#"{"ms":1}"#.into() },
            TransportEvent::FunctionArgsDelta { call_id: "call_a".into(), delta: "10}".into() },
            TransportEvent::FunctionArgsDelta { call_id: "call_c".into(), delta: r#"{"t":"#.into() },
            TransportEvent::FunctionArgsDelta { call_id: "call_c".into(), delta: "1}".into() },
            TransportEvent::FunctionArgsDone { call_id: "call_a".into(), name: "click".into(), arguments: r#"{"x":10}"#.into() },
            TransportEvent::FunctionArgsDone { call_id: "call_b".into(), name: "wait".into(), arguments: r#"{"ms":1}"#.into() },
            TransportEvent::FunctionArgsDone { call_id: "call_c".into(), name: "click".into(), arguments: r#"{"t":1}"#.into() },
            TransportEvent::Completed { usage: Some(expected_usage) },
        ]
    );
    assert_eq!(events.iter().filter(|event| matches!(event, TransportEvent::FunctionArgsDone { .. })).count(), 3);
    assert_eq!(events.iter().filter(|event| matches!(event, TransportEvent::Completed { .. })).count(), 1);
}

#[test]
fn chat_stream_mapper_completes_tool_calls_once_at_eof_without_done_sentinel() {
    let mut mapper = ChatStreamMapper::new();
    let mut events = Vec::new();
    assert_eq!(
        mapper.map(
            &stream_frame(
                json!({"role": "assistant", "tool_calls": [
                    {"index": 0, "id": "call_eof", "type": "function", "function": {"name": "click", "arguments": "{}"}}
                ]}),
                None,
            ),
            &mut events,
        ),
        MapStatus::Event
    );
    assert_eq!(mapper.map(&stream_frame(json!({}), Some("tool_calls")), &mut events), MapStatus::Event);
    assert_eq!(mapper.eof(&mut events), MapStatus::Terminal);
    assert_eq!(
        events,
        vec![
            TransportEvent::FunctionArgsDelta { call_id: "call_eof".into(), delta: "{}".into() },
            TransportEvent::FunctionArgsDone { call_id: "call_eof".into(), name: "click".into(), arguments: "{}".into() },
            TransportEvent::Completed { usage: None },
        ]
    );
    assert!(
        matches!(mapper.map(&done_stream_frame(), &mut events), MapStatus::Invalid(_)),
        "a decoder that completed refuses further frames instead of repeating FunctionArgsDone"
    );
}

fn feed_invalid_tool_stream(frames: &[SseFrame], needle: &str) {
    let mut mapper = ChatStreamMapper::new();
    let mut events = Vec::new();
    let mut status = MapStatus::Event;
    for frame in frames {
        status = mapper.map(frame, &mut events);
        if matches!(status, MapStatus::Invalid(_)) {
            break;
        }
        assert_eq!(status, MapStatus::Event, "unexpected status before the invalid frame: {events:?}");
    }
    match status {
        MapStatus::Invalid(reason) => assert!(reason.contains(needle), "reason {reason:?} should contain {needle:?}"),
        other => panic!("expected Invalid containing {needle:?}, got {other:?}; events {events:?}"),
    }
    assert!(
        events.iter().all(|event| !matches!(event, TransportEvent::FunctionArgsDone { .. } | TransportEvent::Completed { .. })),
        "an invalid stream must not emit a completed call or a Completed receipt: {events:?}"
    );
}

#[test]
fn chat_stream_mapper_refuses_incomplete_conflicting_and_malformed_tool_call_shapes() {
    let tool = |entry: Value| stream_frame(json!({"tool_calls": [entry]}), None);
    let finish = |reason: &str| stream_frame(json!({}), Some(reason));
    let call = |id: &str, name: &str, args: &str| json!({"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": args}});
    let cases: Vec<(&str, Vec<SseFrame>, &str)> = vec![
        ("missing id at finish", vec![tool(json!({"index": 0, "type": "function", "function": {"name": "click", "arguments": "{}"}})), finish("tool_calls")], "missing an id"),
        ("missing name at finish", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": {"arguments": "{}"}})), finish("tool_calls")], "missing a function name"),
        ("missing arguments at finish", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "click"}})), finish("tool_calls")], "arguments are missing or not a JSON object"),
        ("empty arguments at finish", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": ""}})), finish("tool_calls")], "arguments are missing or not a JSON object"),
        ("malformed JSON arguments", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": r#"{"x":"#}})), finish("tool_calls")], "arguments are missing or not a JSON object"),
        ("unknown tool type", vec![tool(json!({"index": 0, "id": "call_1", "type": "custom", "function": {"name": "click", "arguments": "{}"}}))], "type is not function"),
        ("non-string tool type", vec![tool(json!({"index": 0, "id": "call_1", "type": 5, "function": {"name": "click", "arguments": "{}"}}))], "type is not function"),
        ("empty id", vec![tool(json!({"index": 0, "id": "", "type": "function", "function": {"name": "click", "arguments": "{}"}}))], "id is empty or not a string"),
        ("non-string id", vec![tool(json!({"index": 0, "id": 5, "type": "function", "function": {"name": "click", "arguments": "{}"}}))], "id is empty or not a string"),
        ("empty name", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "", "arguments": "{}"}}))], "function.name is empty or not a string"),
        ("non-string name", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": 5, "arguments": "{}"}}))], "function.name is empty or not a string"),
        ("conflicting later name for the same index", vec![tool(call("call_1", "click", "{}")), tool(json!({"index": 0, "function": {"name": "wait"}}))], "function.name conflicts with its earlier name"),
        ("conflicting shorter name for the same index", vec![tool(call("call_1", "click", "{}")), tool(json!({"index": 0, "function": {"name": "cli"}}))], "function.name conflicts with its earlier name"),
        ("conflicting cumulative name for the same index", vec![tool(call("call_1", "click", "{}")), tool(json!({"index": 0, "function": {"name": "clickagain"}}))], "function.name conflicts with its earlier name"),
        ("primitive JSON arguments are not an object", vec![tool(call("call_1", "click", "true")), finish("tool_calls")], "arguments are missing or not a JSON object"),
        ("array JSON arguments are not an object", vec![tool(call("call_1", "click", "[]")), finish("tool_calls")], "arguments are missing or not a JSON object"),
        ("missing index", vec![tool(json!({"id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{}"}}))], "no non-negative integer index"),
        ("negative index", vec![tool(json!({"index": -1, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{}"}}))], "no non-negative integer index"),
        ("fractional index", vec![tool(json!({"index": 0.5, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{}"}}))], "no non-negative integer index"),
        ("non-array tool_calls", vec![stream_frame(json!({"tool_calls": {"index": 0}}), None)], "tool_calls is not an array"),
        ("non-object tool call entry", vec![stream_frame(json!({"tool_calls": ["x"]}), None)], "not an object"),
        ("unknown tool call field", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "extra": 1, "function": {"name": "click", "arguments": "{}"}}))], "unsupported field"),
        ("non-object function", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": "click"}))], "function is not an object"),
        ("unknown function field", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": "{}", "extra": 1}}))], "function carries an unsupported field"),
        ("non-string arguments", vec![tool(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "click", "arguments": 5}}))], "arguments is not a string"),
        ("conflicting id for the same index", vec![tool(call("call_1", "click", "{}")), tool(json!({"index": 0, "id": "call_2"}))], "conflicts with its earlier id"),
        ("id repeated across indices", vec![stream_frame(json!({"tool_calls": [
            call("call_1", "click", "{}"),
            {"index": 1, "id": "call_1", "type": "function", "function": {"name": "wait", "arguments": "{}"}}
        ]}), None)], "repeats an id used by another index"),
        ("conflicting ids for one index in one chunk", vec![stream_frame(json!({"tool_calls": [
            call("call_1", "click", "{}"),
            {"index": 0, "id": "call_2", "type": "function", "function": {"name": "click", "arguments": "{}"}}
        ]}), None)], "conflicts with its earlier id"),
        ("tool delta after finish_reason stop", vec![finish("stop"), tool(call("call_1", "click", "{}"))], "tool_calls after finish_reason"),
        ("tool delta after finish_reason tool_calls", vec![tool(call("call_1", "click", "{}")), finish("tool_calls"), tool(json!({"index": 0, "function": {"arguments": "1}"}}))], "tool_calls after finish_reason"),
        ("finish_reason tool_calls without any tool call", vec![finish("tool_calls")], "without any tool call delta"),
        ("empty call entry", vec![tool(json!({"index": 0})), finish("tool_calls")], "missing an id"),
        ("legacy function_call delta", vec![stream_frame(json!({"role": "assistant", "function_call": {"name": "click", "arguments": "{}"}}), None)], "legacy function_call"),
    ];
    for (name, frames, needle) in cases {
        let _ = name;
        feed_invalid_tool_stream(&frames, needle);
    }
}

#[test]
fn chat_wire_send_tools_false_keeps_the_shared_active_menu_refusal() {
    let mut provider = chat_provider();
    provider.send_tools = false;
    let (http, received, opens) = transport(provider.clone(), simple_stop_sse());
    let router = router_for(provider.clone(), ModelCapabilities::all(), &http);
    let mut active = ModelRequest::text("qwen-vl", "local-chat", "hi");
    active.tools = Some(vec![json!({"type": "function", "name": "click", "parameters": {}})]);
    let checked = router.check_request(&active).expect_err("an active menu cannot be silently dropped");
    assert!(checked.contains("model.send_tools"), "{checked}");
    let events = collect(router.stream(active, CancelToken::new()));
    assert!(
        matches!(events.last(), Some(TransportEvent::Failed { error }) if error.contains("model.send_tools")),
        "{events:?}"
    );
    assert_eq!(opens.load(Ordering::SeqCst), 0, "the shared refusal happens before a lane is opened");
    assert!(received.try_recv().is_err());

    // An inert catalog with choice none is still accepted and omitted.
    let mut inert = ModelRequest::text("qwen-vl", "local-chat", "hi");
    inert.tools = Some(vec![json!({"type": "function", "name": "click"})]);
    inert.tool_choice = Some("none".into());
    let body = build_body(&provider, &inert).expect("the inert catalog is omitted");
    assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
    router.check_request(&inert).expect("the inert catalog passes preflight");
    let events = collect(router.stream(inert, CancelToken::new()));
    assert_eq!(reply_of(&events), "completed", "{events:?}");
    let post = received.recv_timeout(WAIT).unwrap();
    let raw: Value = serde_json::from_str(&post.body).unwrap();
    assert!(raw.get("tools").is_none() && raw.get("tool_choice").is_none());
    assert_eq!(http.stats().requests, 1);
    hostless_shutdown(&http);
}
