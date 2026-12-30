//! Offline contract for the optional primary HTTP model capability declaration
//! (model.capabilities). No socket is opened and no provider is probed: the
//! declaration is trusted operator input and the router still enforces it.

use hyperreactor_kernel::{
    host::config::{HostConfig, Resolved},
    transport::{
        CancelToken, HttpBackend, HttpFailure, HttpRequest, HttpTransport, ModelCapabilities,
        ModelRequest, ModelRoute, ModelRouter, ModelTransport, ProviderConfig, TransportEvent,
        Wire, build_body, testing::collect,
    },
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

fn http_document(capabilities: Option<Value>) -> Value {
    let mut model = json!({
        "kind": "http",
        "provider": "local-chat",
        "wire": "chat-completions",
        "base_url": "http://127.0.0.1:9/v1/chat/completions",
        "model": "qwen-vl",
        "key_env": "HRT_OFFLINE_FIXTURE"
    });
    if let Some(capabilities) = capabilities {
        model["capabilities"] = capabilities;
    }
    json!({"device": {"url": "page.html"}, "model": model})
}

fn check(
    document: &Value,
) -> Result<(HostConfig, Resolved), Vec<hyperreactor_kernel::host::config::ConfigError>> {
    HostConfig::check(&document.to_string(), 0)
}

#[test]
fn http_model_capabilities_default_and_partial_declarations_resolve() {
    let (config, default) = check(&http_document(None)).expect("omitting capabilities is valid");
    assert!(default.model_routes.is_empty());
    assert_eq!(default.model_capabilities, ModelCapabilities::legacy());
    assert_eq!(
        default.model_capabilities,
        ModelCapabilities {
            text: true,
            image: true,
            video: true,
            audio: false
        },
        "omitted declaration keeps the documented legacy default"
    );
    let serialized = serde_json::to_value(&config).expect("config serializes");
    assert!(
        serialized["model"].get("capabilities").is_none(),
        "an absent optional declaration is not emitted into the serialized shape: {serialized}"
    );

    let (_, empty) =
        check(&http_document(Some(json!({})))).expect("an empty capabilities object is valid");
    assert_eq!(
        empty.model_capabilities,
        ModelCapabilities::legacy(),
        "partial objects default missing fields"
    );

    let (_, audio_only) = check(&http_document(Some(json!({"audio": true}))))
        .expect("only audio needs to be named to enable it; other modalities keep their defaults");
    assert_eq!(
        audio_only.model_capabilities,
        ModelCapabilities {
            text: true,
            image: true,
            video: true,
            audio: true
        },
        "partial declaration merges with the legacy defaults"
    );

    let (_, restricted) = check(&http_document(Some(
        json!({"image": false, "video": false}),
    )))
    .expect("partial restriction is valid");
    assert_eq!(
        restricted.model_capabilities,
        ModelCapabilities {
            text: true,
            image: false,
            video: false,
            audio: false
        },
        "explicit false values survive while omitted fields default"
    );

    let (_, text_only) = check(&http_document(Some(
        json!({"image": false, "video": false, "audio": false}),
    )))
    .expect("text-only declaration is valid");
    assert_eq!(text_only.model_capabilities, ModelCapabilities::text_only());

    let (_, mixed) = check(&http_document(Some(
        json!({"text": false, "image": false, "video": false, "audio": true}),
    )))
    .expect("the declaration uses the ModelCapabilities field semantics");
    assert_eq!(
        mixed.model_capabilities,
        ModelCapabilities {
            text: false,
            image: false,
            video: false,
            audio: true
        },
        "text is not implicitly forced true when explicitly set false"
    );

    let (_, script) = check(&json!({
        "device": {"url": "page.html"},
        "model": {"kind": "script", "path": "unused.json", "provider": "scripted", "model": "scripted"}
    })).expect("scripted models remain valid");
    assert_eq!(
        script.model_capabilities,
        ModelCapabilities::legacy(),
        "scripted models keep legacy defaults"
    );
}

#[test]
fn malformed_or_misplaced_capability_declarations_are_refused_with_their_paths() {
    let unknown = check(&http_document(Some(json!({"audio": true, "vision": true}))))
        .expect_err("unknown modality field is refused");
    let rendered = format!("{unknown:?}");
    assert!(
        rendered.contains("model")
            && rendered.contains("vision")
            && rendered.contains("unknown field"),
        "{rendered}"
    );

    let wrong_type =
        check(&http_document(Some(json!({"audio": "yes"})))).expect_err("audio must be a bool");
    let rendered = format!("{wrong_type:?}");
    assert!(
        rendered.contains("model")
            && rendered.contains("invalid type")
            && rendered.contains("boolean"),
        "{rendered}"
    );

    let script_capabilities = check(&json!({
        "device": {"url": "page.html"},
        "model": {"kind": "script", "path": "unused.json", "capabilities": {"audio": true}}
    }))
    .expect_err("the optional declaration is for HTTP models only");
    let rendered = format!("{script_capabilities:?}");
    assert!(rendered.contains("capabilities"), "{rendered}");

    let mut routed = http_document(Some(json!({"audio": true})));
    routed["model_routes"] = json!([{
        "model": {
            "kind": "http", "provider": "local-chat-second", "wire": "chat-completions",
            "base_url": "http://127.0.0.1:9/v1/chat/completions/second",
            "model": "qwen-second", "key_env": "HRT_OFFLINE_FIXTURE",
            "capabilities": {"audio": true}
        },
        "capabilities": {"text": true, "image": false, "video": false, "audio": true}
    }]);
    let errors =
        check(&routed).expect_err("route-level capabilities stay on model_routes[].capabilities");
    let mismatch = errors
        .iter()
        .find(|error| error.path == "model_routes[0].model.capabilities")
        .expect("the nested declaration is reported at its own path");
    assert!(
        mismatch.message.contains("model_routes[].capabilities"),
        "{mismatch:?}"
    );
    assert!(
        errors
            .iter()
            .all(|error| error.path != "model_routes[0].capabilities"),
        "the route-level declaration itself is valid: {errors:?}"
    );
}

#[test]
fn primary_and_additional_route_capabilities_resolve_independently() {
    let mut document = http_document(Some(json!({"audio": true})));
    document["model_routes"] = json!([{
        "model": {
            "kind": "http", "provider": "local-chat-second", "wire": "chat-completions",
            "base_url": "http://127.0.0.1:9/v1/chat/completions/second",
            "model": "qwen-second", "key_env": "HRT_OFFLINE_FIXTURE"
        },
        "capabilities": {"image": false, "video": false}
    }]);
    let (_, resolved) =
        check(&document).expect("additional routes still resolve beside the primary declaration");
    assert_eq!(
        resolved.model_capabilities,
        ModelCapabilities {
            text: true,
            image: true,
            video: true,
            audio: true
        },
        "the primary keeps its own declaration"
    );
    assert_eq!(resolved.model_routes.len(), 1);
    assert_eq!(
        resolved.model_routes[0].1,
        ModelCapabilities {
            text: true,
            image: false,
            video: false,
            audio: false
        },
        "the additional route keeps its own partial declaration"
    );
    let primary = resolved.model.as_ref().expect("primary exists");
    assert_eq!(primary.provider(), "local-chat");
    assert_eq!(primary.model(), "qwen-vl");

    let mut default_primary = document.clone();
    default_primary["model"]
        .as_object_mut()
        .unwrap()
        .remove("capabilities");
    let (_, resolved_default) =
        check(&default_primary).expect("a default primary beside additional routes still resolves");
    assert_eq!(
        resolved_default.model_capabilities,
        ModelCapabilities::legacy(),
        "omitted primary stays legacy"
    );
    assert!(
        !resolved_default.model_routes[0].1.audio,
        "the additional route keeps its own declaration"
    );
}

struct RecordedBackend {
    posts: mpsc::Sender<HttpRequest>,
    reply: Vec<u8>,
}

impl HttpBackend for RecordedBackend {
    fn open(&self, request: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        let _ = self.posts.send(request.clone());
        Ok(Box::new(Cursor::new(self.reply.clone())))
    }
    fn direct_connect_us(&self) -> Option<u64> {
        Some(11)
    }
    fn interrupt(&self) {}
}

fn transport(
    provider: ProviderConfig,
    reply: Vec<u8>,
) -> (HttpTransport, mpsc::Receiver<HttpRequest>, Arc<AtomicUsize>) {
    let (posts, received) = mpsc::channel();
    let opens = Arc::new(AtomicUsize::new(0));
    let counter = opens.clone();
    let http = HttpTransport::with_backend(
        provider,
        "offline-fixture-key",
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::new(RecordedBackend {
                posts: posts.clone(),
                reply: reply.clone(),
            })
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

fn chat_stop_sse() -> Vec<u8> {
    let role = json!({
        "id": "chatcmpl-offline", "object": "chat.completion.chunk", "created": 1, "model": "qwen-vl",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": null}]
    });
    let stop = json!({
        "id": "chatcmpl-offline", "object": "chat.completion.chunk", "created": 1, "model": "qwen-vl",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    format!("data: {role}\n\ndata: {stop}\n\ndata: [DONE]\n\n").into_bytes()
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
fn default_legacy_chat_route_still_rejects_audio_before_any_backend_open() {
    let provider = chat_provider();
    let request = audio_request();
    // The wire encoder can carry audio; the refusal is the legacy capability declaration.
    let body =
        build_body(&provider, &request).expect("the Chat wire itself can encode input_audio");
    assert!(
        serde_json::to_string(&body)
            .unwrap()
            .contains("\"input_audio\"")
    );

    let (http, received, opens) = transport(provider.clone(), chat_stop_sse());
    let router = ModelRouter::new(vec![ModelRoute::new(
        provider,
        ModelCapabilities::legacy(),
        Arc::new(http.clone()),
    )]);
    let checked = router
        .check_request(&request)
        .expect_err("default legacy capabilities still refuse audio");
    assert!(checked.contains("declares no audio input"), "{checked}");
    let events = collect(router.stream(request, CancelToken::new()));
    assert!(
        matches!(events.last(), Some(TransportEvent::Failed { error }) if error.contains("declares no audio input")),
        "{events:?}"
    );
    assert_eq!(
        opens.load(Ordering::SeqCst),
        0,
        "the rejected audio request opens no backend"
    );
    assert!(received.try_recv().is_err());
    assert_eq!(http.stats().requests, 0);
    assert!(http.wait_quiescent(WAIT));
}

#[test]
fn declared_audio_capability_lets_the_chat_route_send_input_audio_to_the_backend() {
    let provider = chat_provider();
    let capabilities = ModelCapabilities {
        audio: true,
        ..ModelCapabilities::legacy()
    };
    let (http, received, opens) = transport(provider.clone(), chat_stop_sse());
    let router = ModelRouter::new(vec![ModelRoute::new(
        provider,
        capabilities,
        Arc::new(http.clone()),
    )]);
    let request = audio_request();
    router
        .check_request(&request)
        .expect("declared audio capability accepts the audio request");
    let events = collect(router.stream(request, CancelToken::new()));
    assert!(
        matches!(events.last(), Some(TransportEvent::Completed { .. })),
        "{events:?}"
    );
    let post = received
        .recv_timeout(WAIT)
        .expect("the audio request reached the HTTP backend");
    let body: Value = serde_json::from_str(&post.body).expect("HTTP body is JSON");
    let messages = body["messages"].as_array().expect("Chat messages");
    let user_content = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m.get("content"))
        .expect("a user message");
    let parts = user_content.as_array().expect("multimodal parts");
    let audio = parts
        .iter()
        .find(|part| part["type"] == "input_audio")
        .expect("input_audio part on the wire");
    assert_eq!(
        audio["input_audio"],
        json!({"data": "UklGRg==", "format": "wav"})
    );
    assert!(
        parts
            .iter()
            .any(|part| part["type"] == "text" && part["text"] == "listen")
    );
    assert!(body.get("input").is_none());
    assert!(body.get("tools").is_none());
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    assert_eq!(http.stats().completed, 1);
    assert!(http.wait_quiescent(WAIT));
}
