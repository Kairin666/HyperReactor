//! Multi-provider routing and declared model capabilities.
//!
//! One `ModelTransport` may serve several provider endpoints. Each route names
//! the provider rules (`ProviderConfig`: endpoint, allowed models and efforts,
//! output cap and tool policy), declares which input modalities the route can
//! accept, and carries the transport that writes to that endpoint. Requests are
//! matched by `(provider, model)`; a mismatch is rejected before any stream is
//! opened and is never sent to another route or to a default account.

use super::{
    CancelToken, EventSink, ModelRequest, ModelTransport, ProviderConfig, TransportError, TransportEvent,
    request::dispatch_body,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// Input modalities a route accepts. The legacy default keeps text, image and
/// pre-rolled video frames, and refuses raw audio as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelCapabilities {
    pub text: bool,
    pub image: bool,
    pub video: bool,
    pub audio: bool,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self::legacy()
    }
}

impl ModelCapabilities {
    pub const fn legacy() -> Self {
        Self {
            text: true,
            image: true,
            video: true,
            audio: false,
        }
    }
    pub const fn all() -> Self {
        Self {
            text: true,
            image: true,
            video: true,
            audio: true,
        }
    }
    pub const fn text_only() -> Self {
        Self {
            text: true,
            image: false,
            video: false,
            audio: false,
        }
    }
}

/// The kind of content a block carries, as a capability check sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputModality {
    Text,
    Image,
    Video,
    Audio,
}

impl InputModality {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }
}

impl ModelCapabilities {
    pub const fn supports(self, modality: InputModality) -> bool {
        match modality {
            InputModality::Text => self.text,
            InputModality::Image => self.image,
            InputModality::Video => self.video,
            InputModality::Audio => self.audio,
        }
    }
}

/// One provider endpoint: its validation rules, declared capabilities and the
/// transport that actually writes the request to it.
#[derive(Clone)]
pub struct ModelRoute {
    pub provider: ProviderConfig,
    pub capabilities: ModelCapabilities,
    pub transport: Arc<dyn ModelTransport + Send + Sync>,
}

impl ModelRoute {
    pub fn new(
        provider: ProviderConfig,
        capabilities: ModelCapabilities,
        transport: Arc<dyn ModelTransport + Send + Sync>,
    ) -> Self {
        Self {
            provider,
            capabilities,
            transport,
        }
    }

    /// Whether this route serves the pair. A provider with a model list serves
    /// only those models; `None` accepts any model.
    pub fn serves(&self, provider: &str, model: &str) -> bool {
        if self.provider.name != provider {
            return false;
        }
        match &self.provider.models {
            Some(rules) => rules.iter().any(|rule| rule.name == model),
            None => true,
        }
    }
}

impl std::fmt::Debug for ModelRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelRoute")
            .field("provider", &self.provider.name)
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

/// Routes requests by `(provider, model)` to that endpoint's transport.
pub struct ModelRouter {
    routes: Vec<ModelRoute>,
}

impl std::fmt::Debug for ModelRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelRouter")
            .field("routes", &self.routes.len())
            .finish()
    }
}

impl ModelRouter {
    pub fn new(routes: Vec<ModelRoute>) -> Self {
        Self { routes }
    }

    pub fn routes(&self) -> &[ModelRoute] {
        &self.routes
    }

    pub fn route(&self, provider: &str, model: &str) -> Option<&ModelRoute> {
        self.routes.iter().find(|route| route.serves(provider, model))
    }

    pub fn capabilities(&self, provider: &str, model: &str) -> Option<ModelCapabilities> {
        self.route(provider, model).map(|route| route.capabilities)
    }
}

impl ModelTransport for ModelRouter {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.stream_dispatch(req.into(), cancel, sink);
    }

    fn stream_dispatch(&self, dispatch: super::DispatchRequest, cancel: CancelToken, sink: EventSink) {
        let req = &dispatch.request;
        let Some(route) = self.route(&req.provider, &req.model) else {
            let _ = sink.send(TransportEvent::Failed {
                error: format!(
                    "no model route for provider `{}` model `{}`",
                    req.provider, req.model
                ),
            });
            cancel.acknowledge();
            return;
        };
        if let Err(error) = dispatch_body(&route.provider, req) {
            let _ = sink.send(TransportEvent::Failed {
                error: error.to_string(),
            });
            cancel.acknowledge();
            return;
        }
        if let Err(error) = declared_modalities(route, req) {
            let _ = sink.send(TransportEvent::Failed {
                error: error.to_string(),
            });
            cancel.acknowledge();
            return;
        }
        route.transport.stream_dispatch(dispatch, cancel, sink);
    }

    fn route_ok(&self, provider: &str, model: &str) -> Result<(), String> {
        if self.route(provider, model).is_some() {
            Ok(())
        } else {
            Err(format!(
                "no model route for provider `{provider}` model `{model}`"
            ))
        }
    }

    fn check_request(&self, req: &ModelRequest) -> Result<(), String> {
        self.checked_route(req)?.transport.check_request(req)
    }

    fn supports_shared_dispatch(&self, provider: &str, model: &str) -> bool {
        self.route(provider, model)
            .is_some_and(|route| route.transport.supports_shared_dispatch(provider, model))
    }

    fn sends_tools(&self, provider: &str, model: &str) -> Option<bool> {
        // Ask the route's real transport, not its routing config: an embedded
        // custom transport may serialize under a different policy.
        self.route(provider, model)
            .and_then(|route| route.transport.sends_tools(provider, model))
    }

    fn check_dispatch(&self, req: &mut super::DispatchRequest) -> Result<(), String> {
        self.checked_route(&req.request)?.transport.check_dispatch(req)
    }

    fn capabilities(&self, provider: &str, model: &str) -> Option<ModelCapabilities> {
        self.route(provider, model).map(|route| route.capabilities)
    }
}

impl ModelRouter {
    fn checked_route(&self, req: &ModelRequest) -> Result<&ModelRoute, String> {
        let route = self
            .route(&req.provider, &req.model)
            .ok_or_else(|| {
                format!(
                    "no model route for provider `{}` model `{}`",
                    req.provider, req.model
                )
            })?;
        dispatch_body(&route.provider, req).map_err(|error| error.to_string())?;
        declared_modalities(route, req).map_err(|error| error.to_string())?;
        Ok(route)
    }
}

/// Content-level backstop for declared route capabilities. The host already
/// omits or refuses unsupported media feeds before assembly, but a route that
/// declares no image/audio input must never be handed such content through
/// history, direct construction or a custom caller. Rejection is typed and
/// happens in preflight (`check_request`/`check_dispatch`) and again before
/// the inner transport's `stream_dispatch`; nothing reaches the endpoint.
///
/// The scan is iterative over every nested JSON object and array in the input
/// items: message `content` as an array or a single object, `output` arrays or
/// objects of tool/computer result items, and any deeper nesting. Strings are
/// never parsed, so a JSON-encoded text receipt is text rather than a hidden
/// media container. Only an object whose own `type` is a listed media part
/// counts: `input_image`, Chat-shaped `image_url`, `computer_screenshot`
/// (Responses ComputerScreenshotImage) and code-interpreter output `image`
/// (CodeInterpreterOutputImage) are image; `input_audio` is audio. Ordinary
/// `type` fields such as `message`, `output_text`, `function`, `object`,
/// `string`, `array`, `number` or `boolean` are not mistaken for media. Other
/// carriers (for example `input_file`, generated-image result payloads, or a
/// URL/base64 hidden in a plain string) are not classified here; docs list the
/// covered carriers explicitly. The explicit stack keeps the walk independent
/// of input nesting depth (no recursion on untrusted shapes).
fn declared_modalities(route: &ModelRoute, request: &ModelRequest) -> Result<(), TransportError> {
    let mut images = 0usize;
    let mut audio = 0usize;
    let mut stack: Vec<&Value> = request.input.iter().collect();
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(object) => {
                match object.get("type").and_then(Value::as_str) {
                    Some("input_image" | "image_url" | "computer_screenshot" | "image") => images += 1,
                    Some("input_audio") => audio += 1,
                    _ => {}
                }
                for child in object.values() {
                    if matches!(child, Value::Object(_) | Value::Array(_)) {
                        stack.push(child);
                    }
                }
            }
            Value::Array(items) => {
                for child in items {
                    if matches!(child, Value::Object(_) | Value::Array(_)) {
                        stack.push(child);
                    }
                }
            }
            _ => {}
        }
    }
    if images > 0 && !route.capabilities.image {
        return Err(TransportError::Unsupported(
            "route declares no image input; refusing image content",
        ));
    }
    if audio > 0 && !route.capabilities.audio {
        return Err(TransportError::Unsupported(
            "route declares no audio input; refusing audio content",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{Wire, dispatch::DispatchRequest};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct CountingTransport {
        calls: AtomicUsize,
    }

    impl ModelTransport for CountingTransport {
        fn stream_into(&self, _req: ModelRequest, _cancel: CancelToken, _sink: EventSink) {
            self.calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn dummy_provider() -> ProviderConfig {
        ProviderConfig {
            name: "dummy".into(),
            endpoint: "http://127.0.0.1:9/unused".into(),
            wire: Wire::responses(),
            ..ProviderConfig::deepseek_official()
        }
    }

    #[test]
    fn check_dispatch_refuses_nested_media_before_the_inner_transport() {
        let inner = Arc::new(CountingTransport::default());
        let router = ModelRouter::new(vec![ModelRoute::new(dummy_provider(), ModelCapabilities::text_only(), inner.clone())]);
        for item in [
            serde_json::json!({"type":"function_call_output","call_id":"c","output":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]}),
            serde_json::json!({"role":"user","content":{"type":"input_image","image_url":"data:image/png;base64,AAAA"}}),
            serde_json::json!({"type":"custom_tool_call_output","call_id":"c","output":{"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="}}),
            serde_json::json!({"type":"function_call_output","call_id":"c","output":[{"type":"computer_screenshot","image_url":"data:image/png;base64,AAAA"}]}),
            serde_json::json!({"type":"code_interpreter_call","id":"ci_1","status":"completed","outputs":[{"type":"image","url":"data:image/png;base64,AAAA"}]}),
        ] {
            let mut request = ModelRequest::text("m", "dummy", "hi");
            request.input.push(item);
            let mut dispatch = DispatchRequest::from(request);
            let error = router.check_dispatch(&mut dispatch).expect_err("nested media must be refused by check_dispatch");
            assert!(error.contains("declares no image input") || error.contains("declares no audio input"), "{error}");
        }
        assert_eq!(inner.calls.load(Ordering::SeqCst), 0, "the inner transport must not be called");
    }
}

