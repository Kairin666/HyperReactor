//! Provider *wire* adapters: the pluggable seam between a [ModelRequest]
//! and the request bytes one provider endpoint accepts, plus the response
//! decoder for that wire.
//!
//! The default wire is the Responses preset. Its typed encoder, shared
//! prepared-image slot handling and byte order are unchanged; it is simply
//! reached through [ResponsesWire] instead of living in the HTTP worker.
//! [ChatCompletionsWire] is the first alternative wire: it maps the same
//! Responses-shaped host input onto an OpenAI Chat Completions request
//! (messages, function tools, tool_choice, function call history, text,
//! image_url with optional detail, and input_audio with {data, format}) and
//! decodes the matching chat.completion.chunk SSE stream, including streaming
//! function tool calls.
//!
//! The Chat wire deliberately supports a bounded subset. Function tools are
//! translated without dropping fields; custom tools, tool search, reasoning
//! history and unknown content parts are refused with a typed
//! TransportError::Unsupported during preflight, before a lane is acquired or
//! a request is serialized: nothing is silently dropped.
//!
//! An embedder may plug its own adapter into ProviderConfig::wire via
//! Wire::custom. The stream dialect of a custom adapter is still one of the
//! built-in decoders selected by content sniffing in [StreamMapper].

use super::{
    ModelRequest, ProviderConfig, TransportError, TransportEvent,
    dispatch::ImageSlots,
    events::{MapStatus, ResponseMapper},
    sse::SseFrame,
};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, fmt, sync::Arc};

/// Identifier of the built-in Responses wire.
pub const RESPONSES_WIRE_ID: &str = "responses";
/// Identifier of the built-in OpenAI Chat Completions wire.
pub const CHAT_COMPLETIONS_WIRE_ID: &str = "chat-completions";

/// One validated request view handed to a [WireAdapter]. tools and
/// tool_choice are already filtered by the provider's send_tools policy,
/// exactly as the old Responses body saw them.
#[derive(Debug, Clone, Copy)]
pub struct WireRequest<'a> {
    pub model: &'a str,
    pub input: &'a [Value],
    pub instructions: Option<&'a str>,
    pub max_output_tokens: Option<u32>,
    pub effort: Option<&'a str>,
    pub tools: Option<&'a [Value]>,
    pub tool_choice: Option<&'a str>,
    pub stream: bool,
}

impl<'a> WireRequest<'a> {
    /// Borrow the fields of a request without its provider rules.
    pub fn new(model: &'a str, input: &'a [Value]) -> Self {
        Self {
            model,
            input,
            instructions: None,
            max_output_tokens: None,
            effort: None,
            tools: None,
            tool_choice: None,
            stream: true,
        }
    }
}

/// Read-only view of the prepared image URLs recorded by one dispatch. A slot
/// stands at the exact (message, part) coordinate whose
/// input[message]["content"][part]["image_url"] is the empty placeholder.
#[derive(Clone, Copy)]
pub struct PreparedImages<'a> {
    slots: &'a ImageSlots,
}

impl<'a> PreparedImages<'a> {
    pub(crate) fn new(slots: &'a ImageSlots) -> Self {
        Self { slots }
    }

    pub(crate) fn slots(&self) -> &'a ImageSlots {
        self.slots
    }

    /// Number of prepared image slots.
    pub fn len(&self) -> usize {
        self.slots.urls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.urls.is_empty()
    }

    /// Index of the input message that carries the slots.
    pub fn message(&self) -> usize {
        self.slots.message
    }

    /// Prepared URL for the placeholder at input[message]["content"][part].
    pub fn url(&self, message: usize, part: usize) -> Option<&'a str> {
        if message != self.slots.message {
            return None;
        }
        self.slots
            .urls
            .iter()
            .find(|slot| slot.part == part)
            .map(|slot| slot.url.as_ref().as_ref())
    }

    /// Slots in content order as (part index, url).
    pub fn iter(&self) -> impl Iterator<Item = (usize, &'a str)> + '_ {
        self.slots
            .urls
            .iter()
            .map(|slot| (slot.part, slot.url.as_ref().as_ref()))
    }
}

impl fmt::Debug for PreparedImages<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedImages")
            .field("message", &self.message())
            .field("slots", &self.len())
            .finish()
    }
}

/// A request wire protocol.
///
/// validate is the provider-independent (but provider-policy-aware) wire
/// check run by every dispatch_body, hence by check_request, check_dispatch,
/// ModelRouter preflight and the HTTP worker. encode turns an already
/// validated request into the exact JSON body. encode is called at most once
/// per admitted request and always after validate.
pub trait WireAdapter: Send + Sync {
    /// Stable wire identifier. "responses" is reserved for the built-in
    /// encoder; custom adapters should use a unique name.
    fn id(&self) -> &str;

    /// Full wire-level validation. Returns a typed error; no request may be
    /// sent when this fails.
    fn validate(&self, provider: &ProviderConfig, request: &ModelRequest) -> Result<(), TransportError>;

    /// Serialize the JSON body. images is Some only for a properly recorded
    /// shared-slot dispatch and only when accepts_prepared_images returned
    /// true.
    fn encode<'a>(
        &self,
        request: &WireRequest<'a>,
        images: Option<PreparedImages<'a>>,
    ) -> Result<String, TransportError>;

    /// Whether the wire knows the Responses shared prepared-image slot layout.
    /// The host only hands slots to transports whose wire opts in here; every
    /// other wire receives complete owned URLs from assembly.
    fn accepts_prepared_images(&self) -> bool {
        false
    }

    /// Whether the real wire of a provider with this config carries tools
    /// and tool_choice. Both built-in wires follow provider.send_tools and
    /// declare that truthfully; a custom wire inherits the same default.
    fn sends_tools(&self, provider: &ProviderConfig) -> bool {
        provider.send_tools
    }
}

/// A wire selection: a pluggable handle stored on ProviderConfig.
///
/// Equality is by adapter id (or allocation identity), so cloned providers
/// stay equal and presets compare as before. Debug never contains
/// credentials (there are none in a wire).
#[derive(Clone)]
pub struct Wire(Arc<dyn WireAdapter>);

impl Wire {
    /// The built-in Responses wire (default).
    pub fn responses() -> Self {
        Self(Arc::new(ResponsesWire))
    }

    /// The built-in OpenAI Chat Completions wire.
    pub fn chat_completions() -> Self {
        Self(Arc::new(ChatCompletionsWire))
    }

    /// Plug an embedder-supplied wire adapter.
    pub fn custom(adapter: Arc<dyn WireAdapter>) -> Self {
        Self(adapter)
    }

    /// Look up a built-in wire by its config identifier.
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            RESPONSES_WIRE_ID => Some(Self::responses()),
            CHAT_COMPLETIONS_WIRE_ID => Some(Self::chat_completions()),
            _ => None,
        }
    }

    pub fn id(&self) -> &str {
        self.0.id()
    }

    pub fn adapter(&self) -> &dyn WireAdapter {
        self.0.as_ref()
    }

    pub fn is_responses(&self) -> bool {
        self.id() == RESPONSES_WIRE_ID
    }

    pub fn is_chat_completions(&self) -> bool {
        self.id() == CHAT_COMPLETIONS_WIRE_ID
    }
}

impl Default for Wire {
    fn default() -> Self {
        Self::responses()
    }
}

impl PartialEq for Wire {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.id() == other.id()
    }
}

impl Eq for Wire {}

impl fmt::Debug for Wire {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Wire({})", self.id())
    }
}

// ---------------------------------------------------------------------------
// Responses wire: the built-in typed encoder, byte-for-byte unchanged.
// ---------------------------------------------------------------------------

/// The Responses wire. Encoding is delegated to the original typed body
/// encoder (including shared prepared-image slots and the immutable encoded
/// body cache); this type only routes the request through the adapter seam.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ResponsesWire;

impl WireAdapter for ResponsesWire {
    fn id(&self) -> &str {
        RESPONSES_WIRE_ID
    }

    fn validate(&self, _provider: &ProviderConfig, _request: &ModelRequest) -> Result<(), TransportError> {
        // Provider rules are checked by the shared checked_body before any
        // adapter runs. The Responses wire places no further restriction on
        // the request content, exactly as before.
        Ok(())
    }

    fn encode<'a>(
        &self,
        request: &WireRequest<'a>,
        images: Option<PreparedImages<'a>>,
    ) -> Result<String, TransportError> {
        super::dispatch::encode_responses_request(request, images)
    }

    fn accepts_prepared_images(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Chat Completions wire: request mapping.
// ---------------------------------------------------------------------------

const CHAT_TOOL_CHOICE_UNSUPPORTED: &str = "chat-completions wire tool_choice must be auto, required or none";
const CHAT_TOOL_CHOICE_NEEDS_TOOLS: &str = "chat-completions wire active tool_choice requires a non-empty function tool menu";
const CHAT_TOOL_UNSUPPORTED: &str = "chat-completions wire only supports function tool definitions with a non-empty name";
const CHAT_TOOL_FIELD_UNSUPPORTED: &str = "chat-completions wire function tool definitions may carry only type, name, description, parameters and strict";
const CHAT_FUNCTION_CALL_UNSUPPORTED: &str = "chat-completions wire function_call history requires call_id, name and a string arguments (optional id and status=completed)";
const CHAT_FUNCTION_CALL_OUTPUT_UNSUPPORTED: &str = "chat-completions wire function_call_output history requires call_id and a string output";
const CHAT_TOOL_HISTORY_PAIRING_UNSUPPORTED: &str = "chat-completions wire history must pair each function_call with a unique later function_call_output";
const CHAT_TOOL_HISTORY_UNSUPPORTED: &str = "chat-completions wire does not support custom tool-call, tool search or reasoning history items";
const CHAT_REASONING_HISTORY_UNSUPPORTED: &str = "chat-completions wire does not support reasoning history items";
const CHAT_ROLE_UNSUPPORTED: &str = "chat-completions wire only supports system, developer, user and assistant message roles";
const CHAT_INPUT_ITEM_UNSUPPORTED: &str = "chat-completions wire only accepts message items with a role and content";
const CHAT_MESSAGE_UNSUPPORTED: &str = "chat-completions wire message items may carry only role, content and optional type=message";
const CHAT_CONTENT_UNSUPPORTED: &str = "chat-completions wire accepts message content as a string or a content-part array";
const CHAT_TEXT_PART_UNSUPPORTED: &str = "chat-completions wire text parts require a string text and no extra fields";
const CHAT_IMAGE_PART_UNSUPPORTED: &str = "chat-completions wire input_image requires a non-empty image_url and optional detail auto|low|high";
const CHAT_AUDIO_PART_UNSUPPORTED: &str = "chat-completions wire input_audio requires a base64 data URL (wav or mp3) or {input_audio:{data,format}}";
const CHAT_MEDIA_ROLE_UNSUPPORTED: &str = "chat-completions wire only allows input_image and input_audio in user messages";
const CHAT_PART_UNSUPPORTED: &str = "chat-completions wire only supports input_text, output_text, input_image and input_audio content parts";
const CHAT_EMPTY_MESSAGES_UNSUPPORTED: &str = "chat-completions wire requires at least one message";
const CHAT_EMPTY_CONTENT_UNSUPPORTED: &str = "chat-completions wire requires non-empty message content";

const fn chat_unsupported(message: &'static str) -> TransportError {
    TransportError::Unsupported(message)
}

/// The built-in OpenAI Chat Completions wire.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChatCompletionsWire;

impl WireAdapter for ChatCompletionsWire {
    fn id(&self) -> &str {
        CHAT_COMPLETIONS_WIRE_ID
    }

    fn validate(&self, provider: &ProviderConfig, request: &ModelRequest) -> Result<(), TransportError> {
        // Tool policy: when the provider forwards tools, validate the active
        // function catalog and choice exactly as they will be encoded. With
        // send_tools=false the shared checked_body/dispatch_body rules apply
        // unchanged (active menus are refused before a lane is opened, while
        // an inert catalog with choice "none" is omitted).
        if provider.send_tools {
            let _ = plan_tools(request.tools.as_deref(), request.tool_choice.as_deref())?;
        }
        // Structural validation borrows from the request: no URL, base64
        // payload, text or tool argument is copied here. encode reuses the
        // same planner.
        let _ = plan_messages(&request.input, request.instructions.as_deref())?;
        Ok(())
    }

    fn encode<'a>(
        &self,
        request: &WireRequest<'a>,
        images: Option<PreparedImages<'a>>,
    ) -> Result<String, TransportError> {
        // This wire never advertises shared-slot support. A slotted dispatch
        // must be refused, not silently serialized with empty URL strings.
        if images.is_some_and(|images| !images.is_empty()) {
            return Err(chat_unsupported(
                "chat-completions wire does not accept prepared image slots",
            ));
        }
        let messages = plan_messages(request.input, request.instructions)?;
        let tools = plan_tools(request.tools, request.tool_choice)?;
        let body = ChatBodySer {
            max_tokens: request.max_output_tokens,
            messages: MessagesSer(&messages),
            model: request.model,
            reasoning_effort: request.effort,
            // A validated request is streaming; the shared check rejects
            // stream=false before the adapter runs.
            stream: true,
            stream_options: StreamOptions { include_usage: true },
            tool_choice: tools.choice,
            tools: (!tools.tools.is_empty()).then_some(ToolsSer(&tools.tools)),
        };
        serde_json::to_string(&body)
            .map_err(|_| TransportError::Protocol("cannot encode request".into()))
    }

    fn accepts_prepared_images(&self) -> bool {
        false
    }

    fn sends_tools(&self, provider: &ProviderConfig) -> bool {
        provider.send_tools
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatPartPlan<'a> {
    Text(&'a str),
    Image {
        url: &'a str,
        detail: Option<&'a str>,
    },
    Audio {
        data: &'a str,
        format: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChatContentPlan<'a> {
    Text(&'a str),
    Parts(Vec<ChatPartPlan<'a>>),
    /// Text fragments of one assistant message (before and/or after tool
    /// calls) joined into a single Chat string at serialization time.
    JoinedText(Vec<&'a str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatToolCallPlan<'a> {
    call_id: &'a str,
    name: &'a str,
    arguments: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatToolPlan<'a> {
    name: &'a str,
    description: Option<&'a str>,
    parameters: Option<&'a Value>,
    strict: Option<bool>,
}

#[derive(Debug)]
struct ChatToolsPlan<'a> {
    tools: Vec<ChatToolPlan<'a>>,
    choice: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChatMessagePlan<'a> {
    Message { role: &'a str, content: ChatContentPlan<'a> },
    AssistantToolCalls { content: Option<ChatContentPlan<'a>>, calls: Vec<ChatToolCallPlan<'a>> },
    ToolResult { call_id: &'a str, content: &'a str },
}

/// Validate and borrow the active function tool catalog for the Chat wire.
/// tool_choice none keeps the inert catalog semantics: the catalog is omitted
/// without being transmitted. auto/required are forwarded as-is and need a
/// non-empty menu. Every other tool kind or field is refused typed.
fn plan_tools<'a>(tools: Option<&'a [Value]>, tool_choice: Option<&'a str>) -> Result<ChatToolsPlan<'a>, TransportError> {
    match tool_choice {
        Some("none") => return Ok(ChatToolsPlan { tools: Vec::new(), choice: None }),
        Some("auto" | "required") => {}
        Some(_) => return Err(chat_unsupported(CHAT_TOOL_CHOICE_UNSUPPORTED)),
        None => {}
    }
    let mut planned = Vec::new();
    if let Some(tools) = tools {
        for tool in tools {
            planned.push(plan_function_tool(tool)?);
        }
    }
    if tool_choice.is_some() && planned.is_empty() {
        return Err(chat_unsupported(CHAT_TOOL_CHOICE_NEEDS_TOOLS));
    }
    Ok(ChatToolsPlan { tools: planned, choice: tool_choice })
}

fn plan_function_tool<'a>(tool: &'a Value) -> Result<ChatToolPlan<'a>, TransportError> {
    let Some(object) = tool.as_object() else {
        return Err(chat_unsupported(CHAT_TOOL_UNSUPPORTED));
    };
    // Check the tool kind before its fields so a differently shaped built-in
    // tool (tool_search, custom, web_search, ...) is reported as unsupported
    // rather than as a malformed function definition.
    if object.get("type").and_then(Value::as_str) != Some("function") {
        return Err(chat_unsupported(CHAT_TOOL_UNSUPPORTED));
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "type" | "name" | "description" | "parameters" | "strict"))
    {
        return Err(chat_unsupported(CHAT_TOOL_FIELD_UNSUPPORTED));
    }
    let Some(name) = object.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) else {
        return Err(chat_unsupported(CHAT_TOOL_UNSUPPORTED));
    };
    let description = match object.get("description") {
        None => None,
        Some(Value::String(description)) => Some(description.as_str()),
        Some(_) => return Err(chat_unsupported(CHAT_TOOL_FIELD_UNSUPPORTED)),
    };
    let parameters = match object.get("parameters") {
        None => None,
        Some(parameters) if parameters.is_object() => Some(parameters),
        Some(_) => return Err(chat_unsupported(CHAT_TOOL_FIELD_UNSUPPORTED)),
    };
    let strict = match object.get("strict") {
        None => None,
        Some(Value::Bool(strict)) => Some(*strict),
        Some(_) => return Err(chat_unsupported(CHAT_TOOL_FIELD_UNSUPPORTED)),
    };
    Ok(ChatToolPlan { name, description, parameters, strict })
}

fn plan_function_call<'a>(object: &'a serde_json::Map<String, Value>) -> Result<ChatToolCallPlan<'a>, TransportError> {
    let fail = || chat_unsupported(CHAT_FUNCTION_CALL_UNSUPPORTED);
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "type" | "call_id" | "name" | "arguments" | "id" | "status"))
    {
        return Err(fail());
    }
    let Some(call_id) = object.get("call_id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
        return Err(fail());
    };
    let Some(name) = object.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) else {
        return Err(fail());
    };
    let Some(arguments) = object.get("arguments").and_then(Value::as_str) else {
        return Err(fail());
    };
    match object.get("id") {
        None => {}
        Some(Value::String(id)) if !id.is_empty() => {}
        Some(_) => return Err(fail()),
    }
    match object.get("status") {
        None | Some(Value::Null) => {}
        Some(Value::String(status)) if status == "completed" => {}
        Some(_) => return Err(fail()),
    }
    Ok(ChatToolCallPlan { call_id, name, arguments })
}

fn plan_function_call_output<'a>(
    object: &'a serde_json::Map<String, Value>,
) -> Result<(&'a str, &'a str), TransportError> {
    let fail = || chat_unsupported(CHAT_FUNCTION_CALL_OUTPUT_UNSUPPORTED);
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "type" | "call_id" | "output" | "id" | "status"))
    {
        return Err(fail());
    }
    let Some(call_id) = object.get("call_id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
        return Err(fail());
    };
    let Some(output) = object.get("output").and_then(Value::as_str) else {
        return Err(fail());
    };
    match object.get("id") {
        None => {}
        Some(Value::String(id)) if !id.is_empty() => {}
        Some(_) => return Err(fail()),
    }
    match object.get("status") {
        None | Some(Value::Null) => {}
        Some(Value::String(status)) if status == "completed" => {}
        Some(_) => return Err(fail()),
    }
    Ok((call_id, output))
}

fn plan_calls_run<'a>(
    input: &'a [Value],
    mut index: usize,
) -> Result<(Vec<ChatToolCallPlan<'a>>, usize), TransportError> {
    let mut calls = Vec::new();
    while index < input.len() {
        let Some(object) = input[index].as_object() else { break };
        if object.get("type").and_then(Value::as_str) != Some("function_call") {
            break;
        }
        calls.push(plan_function_call(object)?);
        index += 1;
    }
    Ok((calls, index))
}

fn register_calls<'a>(
    calls: &[ChatToolCallPlan<'a>],
    seen: &mut std::collections::HashSet<&'a str>,
    open: &mut Vec<&'a str>,
) -> Result<(), TransportError> {
    for call in calls {
        if !seen.insert(call.call_id) {
            return Err(chat_unsupported(CHAT_TOOL_HISTORY_PAIRING_UNSUPPORTED));
        }
        open.push(call.call_id);
    }
    Ok(())
}

fn content_fragments<'a>(content: ChatContentPlan<'a>) -> Option<Vec<&'a str>> {
    match content {
        ChatContentPlan::Text(text) => Some(vec![text]),
        ChatContentPlan::JoinedText(fragments) => Some(fragments),
        ChatContentPlan::Parts(parts) => {
            let mut fragments = Vec::with_capacity(parts.len());
            for part in parts {
                match part {
                    ChatPartPlan::Text(text) => fragments.push(text),
                    _ => return None,
                }
            }
            Some(fragments)
        }
    }
}

fn append_assistant_content<'a>(
    existing: &mut Option<ChatContentPlan<'a>>,
    content: ChatContentPlan<'a>,
) -> Result<(), TransportError> {
    let Some(previous) = existing.take() else {
        *existing = Some(content);
        return Ok(());
    };
    let Some(mut fragments) = content_fragments(previous) else {
        return Err(chat_unsupported(CHAT_CONTENT_UNSUPPORTED));
    };
    let Some(new_fragments) = content_fragments(content) else {
        return Err(chat_unsupported(CHAT_CONTENT_UNSUPPORTED));
    };
    fragments.extend(new_fragments);
    *existing = Some(ChatContentPlan::JoinedText(fragments));
    Ok(())
}

fn is_text_part_kind(kind: &str) -> bool {
    matches!(kind, "input_text" | "output_text" | "text")
}

fn text_part<'a>(
    object: &'a serde_json::Map<String, Value>,
) -> Result<Option<&'a str>, TransportError> {
    let Some(kind) = object.get("type").and_then(Value::as_str).filter(|kind| is_text_part_kind(kind)) else {
        return Ok(None);
    };
    // Responses output_text history may carry the empty annotations array
    // written by archive field edits (and other Responses producers). It is
    // metadata only and dropping an empty list loses nothing. Non-empty
    // annotations carry citations or content we cannot faithfully put on the
    // Chat wire, so they stay fail-closed, as do all other extra fields.
    let annotations_allowed = kind == "output_text";
    if object.keys().any(|key| {
        key != "type"
            && key != "text"
            && !(annotations_allowed && key == "annotations")
    }) {
        return Err(chat_unsupported(CHAT_TEXT_PART_UNSUPPORTED));
    }
    if annotations_allowed {
        match object.get("annotations") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) if items.is_empty() => {}
            Some(_) => return Err(chat_unsupported(CHAT_TEXT_PART_UNSUPPORTED)),
        }
    }
    match object.get("text") {
        Some(Value::String(text)) => Ok(Some(text)),
        _ => Err(chat_unsupported(CHAT_TEXT_PART_UNSUPPORTED)),
    }
}

/// Validates a strict standard base64 payload without decoding it. The exact
/// string is what reaches the provider, so no padding or alphabet is altered.
fn valid_standard_base64(data: &str) -> bool {
    let bytes = data.as_bytes();
    if bytes.len() < 4 || bytes.len() % 4 != 0 {
        return false;
    }
    let padding = bytes.iter().rev().take_while(|&&byte| byte == b'=').count();
    if padding > 2 {
        return false;
    }
    bytes[..bytes.len() - padding]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'+' || *byte == b'/')
}

/// data:audio/<wav|mpeg>;base64,<payload> -> (payload, chat format).
fn audio_from_data_url(url: &str) -> Option<(&str, &'static str)> {
    let (meta, data) = url.strip_prefix("data:")?.split_once(',')?;
    let format = match meta.strip_suffix(";base64")? {
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/mpeg" | "audio/mp3" => "mp3",
        _ => return None,
    };
    valid_standard_base64(data).then_some((data, format))
}

fn plan_audio_part<'a>(
    object: &'a serde_json::Map<String, Value>,
) -> Result<ChatPartPlan<'a>, TransportError> {
    let fail = || chat_unsupported(CHAT_AUDIO_PART_UNSUPPORTED);
    if let Some(url) = object.get("audio_url") {
        if object.keys().any(|key| key != "type" && key != "audio_url") {
            return Err(fail());
        }
        let Some(url) = url.as_str() else { return Err(fail()) };
        let Some((data, format)) = audio_from_data_url(url) else {
            return Err(fail());
        };
        return Ok(ChatPartPlan::Audio { data, format });
    }
    if let Some(audio) = object.get("input_audio") {
        if object.keys().any(|key| key != "type" && key != "input_audio") {
            return Err(fail());
        }
        let Some(audio) = audio.as_object() else { return Err(fail()) };
        if audio.len() != 2 || !audio.contains_key("data") || !audio.contains_key("format") {
            return Err(fail());
        }
        let (Some(data), Some(format)) = (audio.get("data").and_then(Value::as_str), audio.get("format").and_then(Value::as_str)) else {
            return Err(fail());
        };
        let format = match format {
            "wav" => "wav",
            "mp3" => "mp3",
            _ => return Err(fail()),
        };
        if !valid_standard_base64(data) {
            return Err(fail());
        }
        return Ok(ChatPartPlan::Audio { data, format });
    }
    Err(fail())
}

fn plan_image_part<'a>(
    object: &'a serde_json::Map<String, Value>,
) -> Result<ChatPartPlan<'a>, TransportError> {
    let fail = || chat_unsupported(CHAT_IMAGE_PART_UNSUPPORTED);
    if object.keys().any(|key| !matches!(key.as_str(), "type" | "image_url" | "detail")) {
        return Err(fail());
    }
    let Some(url) = object.get("image_url").and_then(Value::as_str).filter(|url| !url.is_empty()) else {
        return Err(fail());
    };
    let detail = match object.get("detail") {
        None | Some(Value::Null) => None,
        Some(Value::String(detail)) if matches!(detail.as_str(), "auto" | "low" | "high") => Some(detail.as_str()),
        Some(_) => return Err(fail()),
    };
    Ok(ChatPartPlan::Image { url, detail })
}

fn plan_content<'a>(
    role: &str,
    content: &'a Value,
) -> Result<ChatContentPlan<'a>, TransportError> {
    match content {
        Value::String(text) => Ok(ChatContentPlan::Text(text)),
        Value::Array(parts) => {
            if parts.is_empty() {
                return Err(chat_unsupported(CHAT_EMPTY_CONTENT_UNSUPPORTED));
            }
            if parts.len() == 1
                && let Some(object) = parts[0].as_object()
                && let Some(text) = text_part(object)?
            {
                // A single text part is the common host message; send it as
                // a plain string for broad OpenAI-compatible support.
                return Ok(ChatContentPlan::Text(text));
            }
            let mut planned = Vec::with_capacity(parts.len());
            for part in parts {
                let Some(object) = part.as_object() else {
                    return Err(chat_unsupported(CHAT_CONTENT_UNSUPPORTED));
                };
                let Some(kind) = object.get("type").and_then(Value::as_str) else {
                    return Err(chat_unsupported(CHAT_PART_UNSUPPORTED));
                };
                if is_text_part_kind(kind) {
                    let Some(text) = text_part(object)? else { unreachable!() };
                    planned.push(ChatPartPlan::Text(text));
                } else if kind == "input_image" {
                    if role != "user" {
                        return Err(chat_unsupported(CHAT_MEDIA_ROLE_UNSUPPORTED));
                    }
                    planned.push(plan_image_part(object)?);
                } else if kind == "input_audio" {
                    if role != "user" {
                        return Err(chat_unsupported(CHAT_MEDIA_ROLE_UNSUPPORTED));
                    }
                    planned.push(plan_audio_part(object)?);
                } else {
                    return Err(chat_unsupported(CHAT_PART_UNSUPPORTED));
                }
            }
            Ok(ChatContentPlan::Parts(planned))
        }
        _ => Err(chat_unsupported(CHAT_CONTENT_UNSUPPORTED)),
    }
}

/// Turn the host's Responses-shaped input into a borrowed Chat message plan.
/// No media bytes are copied; the plan only holds references.
///
/// * message items -> Chat messages (system/developer/user/assistant).
/// * consecutive function_call items -> one assistant message with
///   `tool_calls`; adjacent assistant text before the calls, or after them
///   while no result has been emitted yet, merges into that same message.
///   A new call or assistant text after part of the group was answered is
///   an unrepresentable Chat order and is refused.
/// * function_call_output items -> `role:"tool"` messages carrying
///   `tool_call_id` and the output string.
/// * custom tools, tool search and reasoning history remain refused.
fn plan_messages<'a>(input: &'a [Value], instructions: Option<&'a str>) -> Result<Vec<ChatMessagePlan<'a>>, TransportError> {
    let mut messages: Vec<ChatMessagePlan<'a>> = Vec::with_capacity(input.len() + 1);
    if let Some(instructions) = instructions {
        messages.push(ChatMessagePlan::Message { role: "system", content: ChatContentPlan::Text(instructions) });
    }
    let mut open_calls: Vec<&'a str> = Vec::new();
    let mut seen_calls: std::collections::HashSet<&'a str> = std::collections::HashSet::new();
    let mut index = 0;
    while index < input.len() {
        let Some(object) = input[index].as_object() else {
            return Err(chat_unsupported(CHAT_INPUT_ITEM_UNSUPPORTED));
        };
        let kind = object.get("type").and_then(Value::as_str);
        if let Some(role) = object.get("role").and_then(Value::as_str) {
            if kind.is_some_and(|kind| kind != "message") {
                return Err(chat_unsupported(CHAT_INPUT_ITEM_UNSUPPORTED));
            }
            if object.keys().any(|key| !matches!(key.as_str(), "role" | "content" | "type")) {
                return Err(chat_unsupported(CHAT_MESSAGE_UNSUPPORTED));
            }
            let role = match role {
                "system" | "developer" | "user" | "assistant" => role,
                _ => return Err(chat_unsupported(CHAT_ROLE_UNSUPPORTED)),
            };
            let Some(content) = object.get("content") else {
                return Err(chat_unsupported(CHAT_CONTENT_UNSUPPORTED));
            };
            let content = plan_content(role, content)?;
            if role == "assistant" && !open_calls.is_empty() {
                // Text emitted after a tool call belongs to the same Chat
                // assistant message that carries the open tool_calls.
                let Some(ChatMessagePlan::AssistantToolCalls { content: existing, .. }) = messages.last_mut() else {
                    return Err(chat_unsupported(CHAT_TOOL_HISTORY_PAIRING_UNSUPPORTED));
                };
                append_assistant_content(existing, content)?;
                index += 1;
                continue;
            }
            if !open_calls.is_empty() {
                return Err(chat_unsupported(CHAT_TOOL_HISTORY_PAIRING_UNSUPPORTED));
            }
            if role == "assistant"
                && input.get(index + 1).is_some_and(|next| next.get("type").and_then(Value::as_str) == Some("function_call"))
            {
                let (calls, next) = plan_calls_run(input, index + 1)?;
                register_calls(&calls, &mut seen_calls, &mut open_calls)?;
                messages.push(ChatMessagePlan::AssistantToolCalls { content: Some(content), calls });
                index = next;
                continue;
            }
            messages.push(ChatMessagePlan::Message { role, content });
            index += 1;
            continue;
        }
        match kind {
            Some("function_call") => {
                let (calls, next) = plan_calls_run(input, index)?;
                // A Chat assistant message carries one tool_calls group and
                // must be followed by all of that group's tool results before
                // any next assistant message. Once a result has been emitted
                // the last message is a ToolResult: opening a new call group
                // here would interleave a later result (e.g. c2) behind an
                // unrelated assistant message and is not representable. Fail
                // closed instead of emitting an invalid Chat sequence.
                let continuing_group =
                    matches!(messages.last(), Some(ChatMessagePlan::AssistantToolCalls { .. }));
                if !open_calls.is_empty() && !continuing_group {
                    return Err(chat_unsupported(CHAT_TOOL_HISTORY_PAIRING_UNSUPPORTED));
                }
                register_calls(&calls, &mut seen_calls, &mut open_calls)?;
                if let Some(ChatMessagePlan::AssistantToolCalls { calls: existing, .. }) = messages.last_mut() {
                    existing.extend(calls);
                } else {
                    messages.push(ChatMessagePlan::AssistantToolCalls { content: None, calls });
                }
                index = next;
            }
            Some("function_call_output") => {
                let (call_id, output) = plan_function_call_output(object)?;
                let Some(position) = open_calls.iter().position(|id| *id == call_id) else {
                    return Err(chat_unsupported(CHAT_TOOL_HISTORY_PAIRING_UNSUPPORTED));
                };
                open_calls.remove(position);
                messages.push(ChatMessagePlan::ToolResult { call_id, content: output });
                index += 1;
            }
            Some("custom_tool_call" | "custom_tool_call_output" | "tool_search_call" | "tool_search_output") => {
                return Err(chat_unsupported(CHAT_TOOL_HISTORY_UNSUPPORTED));
            }
            Some("reasoning") => return Err(chat_unsupported(CHAT_REASONING_HISTORY_UNSUPPORTED)),
            _ => return Err(chat_unsupported(CHAT_INPUT_ITEM_UNSUPPORTED)),
        }
    }
    if !open_calls.is_empty() {
        return Err(chat_unsupported(CHAT_TOOL_HISTORY_PAIRING_UNSUPPORTED));
    }
    if messages.is_empty() {
        return Err(chat_unsupported(CHAT_EMPTY_MESSAGES_UNSUPPORTED));
    }
    Ok(messages)
}
// The top-level fields are declared in alphabetical order, which is also the
// order a JSON Value (a BTreeMap) produces. Therefore
// serde_json::to_string(&build_body(..)) is byte-identical to this encoder.
#[derive(Serialize)]
struct ChatBodySer<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    messages: MessagesSer<'a>,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<ToolsSer<'a>>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Clone, Copy)]
struct ToolsSer<'a>(&'a [ChatToolPlan<'a>]);

impl Serialize for ToolsSer<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for tool in self.0 {
            #[derive(Serialize)]
            struct FunctionRef<'a> {
                #[serde(skip_serializing_if = "Option::is_none")]
                description: Option<&'a str>,
                name: &'a str,
                #[serde(skip_serializing_if = "Option::is_none")]
                parameters: Option<&'a Value>,
                #[serde(skip_serializing_if = "Option::is_none")]
                strict: Option<bool>,
            }
            #[derive(Serialize)]
            struct ToolRef<'a> {
                function: FunctionRef<'a>,
                #[serde(rename = "type")]
                kind: &'static str,
            }
            seq.serialize_element(&ToolRef {
                function: FunctionRef {
                    description: tool.description,
                    name: tool.name,
                    parameters: tool.parameters,
                    strict: tool.strict,
                },
                kind: "function",
            })?;
        }
        seq.end()
    }
}

#[derive(Clone, Copy)]
struct MessagesSer<'a>(&'a [ChatMessagePlan<'a>]);

impl Serialize for MessagesSer<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for message in self.0 {
            seq.serialize_element(&MessageSer(message))?;
        }
        seq.end()
    }
}

#[derive(Clone, Copy)]
struct ToolCallsSer<'a>(&'a [ChatToolCallPlan<'a>]);

impl Serialize for ToolCallsSer<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for call in self.0 {
            #[derive(Serialize)]
            struct FunctionRef<'a> {
                arguments: &'a str,
                name: &'a str,
            }
            #[derive(Serialize)]
            struct CallRef<'a> {
                function: FunctionRef<'a>,
                id: &'a str,
                #[serde(rename = "type")]
                kind: &'static str,
            }
            seq.serialize_element(&CallRef {
                function: FunctionRef { arguments: call.arguments, name: call.name },
                id: call.call_id,
                kind: "function",
            })?;
        }
        seq.end()
    }
}

// Member order matches a JSON Value (a BTreeMap): content, role, tool_calls
// for assistant tool calls; content, role, tool_call_id for tool results.
struct MessageSer<'a>(&'a ChatMessagePlan<'a>);

impl Serialize for MessageSer<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            ChatMessagePlan::Message { role, content } => {
                #[derive(Serialize)]
                struct Ref<'a> {
                    content: ContentSer<'a>,
                    role: &'a str,
                }
                Ref { content: ContentSer(content), role }.serialize(serializer)
            }
            ChatMessagePlan::AssistantToolCalls { content, calls } => {
                #[derive(Serialize)]
                struct Ref<'a> {
                    content: Option<ContentSer<'a>>,
                    role: &'static str,
                    tool_calls: ToolCallsSer<'a>,
                }
                Ref {
                    content: content.as_ref().map(ContentSer),
                    role: "assistant",
                    tool_calls: ToolCallsSer(calls),
                }
                .serialize(serializer)
            }
            ChatMessagePlan::ToolResult { call_id, content } => {
                #[derive(Serialize)]
                struct Ref<'a> {
                    content: &'a str,
                    role: &'static str,
                    tool_call_id: &'a str,
                }
                Ref { content, role: "tool", tool_call_id: call_id }.serialize(serializer)
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ContentSer<'a>(&'a ChatContentPlan<'a>);

impl Serialize for ContentSer<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            ChatContentPlan::Text(text) => serializer.serialize_str(text),
            ChatContentPlan::Parts(parts) => {
                use serde::ser::SerializeSeq;
                let mut seq = serializer.serialize_seq(Some(parts.len()))?;
                for part in parts {
                    seq.serialize_element(&PartSer(part))?;
                }
                seq.end()
            }
            ChatContentPlan::JoinedText(fragments) => {
                let joined: String = fragments.concat();
                serializer.serialize_str(&joined)
            }
        }
    }
}

#[derive(Clone, Copy)]
struct PartSer<'a>(&'a ChatPartPlan<'a>);

impl Serialize for PartSer<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            ChatPartPlan::Text(text) => {
                #[derive(Serialize)]
                struct Ref<'a> {
                    text: &'a str,
                    #[serde(rename = "type")]
                    kind: &'static str,
                }
                Ref { text, kind: "text" }.serialize(serializer)
            }
            ChatPartPlan::Image { url, detail } => {
                #[derive(Serialize)]
                struct ImageUrl<'a> {
                    #[serde(skip_serializing_if = "Option::is_none")]
                    detail: Option<&'a str>,
                    url: &'a str,
                }
                #[derive(Serialize)]
                struct Ref<'a> {
                    image_url: ImageUrl<'a>,
                    #[serde(rename = "type")]
                    kind: &'static str,
                }
                Ref { image_url: ImageUrl { detail: *detail, url }, kind: "image_url" }.serialize(serializer)
            }
            ChatPartPlan::Audio { data, format } => {
                #[derive(Serialize)]
                struct InputAudio<'a> {
                    data: &'a str,
                    format: &'static str,
                }
                #[derive(Serialize)]
                struct Ref<'a> {
                    input_audio: InputAudio<'a>,
                    #[serde(rename = "type")]
                    kind: &'static str,
                }
                Ref { input_audio: InputAudio { data, format: *format }, kind: "input_audio" }.serialize(serializer)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Chat Completions wire: SSE response decoding.
// ---------------------------------------------------------------------------

const CHAT_MAX_ERROR_CHARS: usize = 300;

/// Chat function arguments are a JSON object (the serialized function-call
/// arguments), never a bare primitive or array. Both complete validation and
/// the terminal emission use this one check.
fn chat_arguments_are_object(arguments: &str) -> bool {
    !arguments.is_empty()
        && serde_json::from_str::<Value>(arguments).is_ok_and(|value| value.is_object())
}

#[derive(Debug, Default, Clone)]
struct ChatToolCallState {
    call_id: Option<String>,
    name: String,
    arguments: String,
    /// Bytes of `arguments` already delivered as FunctionArgsDelta under the
    /// stable call id (always zero until the id is known).
    arguments_emitted: usize,
}

/// Stateful chat.completion.chunk SSE decoder. One instance per response.
///
/// * choices[0].delta.content (non-empty string) -> TextDelta
/// * delta.reasoning_content / delta.reasoning -> ReasoningDelta
/// * delta.tool_calls[] -> aggregated by index. Argument fragments already
///   started under a known tool-call id become FunctionArgsDelta; on a
///   successful completion each call becomes exactly one FunctionArgsDone
///   before the single Completed carrying the normalized usage receipt.
/// * finish_reason "stop" and "tool_calls" do not terminate the stream: a
///   trailing usage-only chunk (choices: []) and [DONE] may still arrive.
/// * [DONE] (or EOF after a supported finish_reason) -> the pending
///   FunctionArgsDone events and one Completed carrying the usage receipt.
/// * Every other finish_reason (length, content_filter, function_call,
///   unknown) -> Failed (terminal).
/// * Malformed or incomplete tool calls, conflicting or duplicate indices,
///   ids or function names, unknown types, refusals, audio deltas,
///   non-assistant roles or non-zero choice indexes are protocol failures,
///   never dropped content.
/// * Any non-empty content, reasoning or tool delta after finish_reason is a
///   protocol failure, not extra output appended to a completed answer.
/// * Empty message lists and empty content arrays are refused in preflight;
///   output_text history may carry only an empty annotations array (ignored).
#[derive(Debug, Default)]
pub struct ChatStreamMapper {
    counts: BTreeMap<String, u64>,
    finish_reason: Option<String>,
    usage: Option<Value>,
    tool_calls: BTreeMap<u64, ChatToolCallState>,
    terminal: bool,
}

impl ChatStreamMapper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Frames seen per resolved kind (chat.completion.chunk, [DONE], invalid).
    pub fn counts(&self) -> &BTreeMap<String, u64> {
        &self.counts
    }

    fn bump(&mut self, name: &str) {
        *self.counts.entry(name.to_owned()).or_default() += 1;
    }

    /// Maps one Chat SSE frame. See the type documentation for the exact
    /// covered subset.
    pub fn map(&mut self, frame: &SseFrame, out: &mut Vec<TransportEvent>) -> MapStatus {
        if self.terminal {
            return MapStatus::Invalid("chat stream continued after completion");
        }
        let data = frame.data.trim();
        if data == "[DONE]" {
            self.bump("[DONE]");
            if matches!(self.finish_reason.as_deref(), Some("stop" | "tool_calls")) {
                return self.complete(out);
            }
            return MapStatus::Invalid("chat stream ended without finish_reason=stop|tool_calls");
        }
        let value: Value = match serde_json::from_str(data) {
            Ok(value) => value,
            Err(_) => {
                self.bump("invalid");
                return MapStatus::Invalid("payload is not JSON");
            }
        };
        let Some(object) = value.as_object() else {
            self.bump("invalid");
            return MapStatus::Invalid("chat chunk is not an object");
        };
        if let Some(error) = object.get("error").filter(|error| !error.is_null()) {
            self.bump("error");
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| object.get("message").and_then(Value::as_str))
                .or_else(|| error.get("code").and_then(Value::as_str))
                .unwrap_or("chat completion error");
            out.push(TransportEvent::Failed { error: super::sanitize(message, CHAT_MAX_ERROR_CHARS) });
            return MapStatus::Terminal;
        }
        self.bump("chat.completion.chunk");
        if let Some(usage) = object.get("usage").filter(|usage| !usage.is_null()) {
            if usage.is_object() {
                self.usage = Some(normalize_usage(usage));
            } else {
                return MapStatus::Invalid("chat chunk usage is not an object");
            }
        }
        let Some(choices) = object.get("choices").and_then(Value::as_array) else {
            return MapStatus::Invalid("chat chunk has no choices array");
        };
        for choice in choices {
            let Some(choice) = choice.as_object() else {
                return MapStatus::Invalid("chat choice is not an object");
            };
            match choice.get("index") {
                None | Some(Value::Null) => {}
                Some(index) if index.as_u64() == Some(0) => {}
                Some(_) => return MapStatus::Invalid("chat multiple choices are not supported"),
            }
            let Some(delta) = choice.get("delta") else {
                return MapStatus::Invalid("chat choice has no delta");
            };
            if let Some(delta) = delta.as_object() {
                if let Some(status) = self.apply_delta(delta, out) {
                    return status;
                }
            } else if !delta.is_null() {
                return MapStatus::Invalid("chat choice delta is not an object");
            }
            match choice.get("finish_reason") {
                None | Some(Value::Null) => {}
                Some(Value::String(reason)) => {
                    if self.finish_reason.is_some() {
                        return MapStatus::Invalid("chat stream repeats finish_reason");
                    }
                    match reason.as_str() {
                        "stop" | "tool_calls" => {
                            if let Some(status) = self.validate_tool_calls(reason) {
                                return status;
                            }
                            self.finish_reason = Some(reason.clone());
                        }
                        "length" | "content_filter" => {
                            out.push(TransportEvent::Failed {
                                error: format!("chat completion ended with finish_reason={reason}"),
                            });
                            return MapStatus::Terminal;
                        }
                        "function_call" => {
                            out.push(TransportEvent::Failed {
                                error: "chat legacy function_call finish_reason is not supported".to_owned(),
                            });
                            return MapStatus::Terminal;
                        }
                        other => {
                            out.push(TransportEvent::Failed {
                                error: format!("chat completion ended with unsupported finish_reason={other}"),
                            });
                            return MapStatus::Terminal;
                        }
                    }
                }
                Some(_) => return MapStatus::Invalid("chat finish_reason is not a string"),
            }
        }
        MapStatus::Event
    }

    fn validate_tool_calls(&self, reason: &str) -> Option<MapStatus> {
        if reason == "tool_calls" && self.tool_calls.is_empty() {
            return Some(MapStatus::Invalid("chat finish_reason=tool_calls without any tool call delta"));
        }
        for state in self.tool_calls.values() {
            if state.call_id.is_none() {
                return Some(MapStatus::Invalid("chat tool call is missing an id"));
            }
            if state.name.is_empty() {
                return Some(MapStatus::Invalid("chat tool call is missing a function name"));
            }
            if !chat_arguments_are_object(&state.arguments) {
                return Some(MapStatus::Invalid("chat tool call arguments are missing or not a JSON object"));
            }
        }
        None
    }

    /// Emit the pending FunctionArgsDone events (exactly once each), then the
    /// single normalized Completed receipt.
    fn complete(&mut self, out: &mut Vec<TransportEvent>) -> MapStatus {
        for state in self.tool_calls.values() {
            let Some(call_id) = state.call_id.clone() else {
                return MapStatus::Invalid("chat tool call is missing an id at completion");
            };
            if state.name.is_empty() || !chat_arguments_are_object(&state.arguments) {
                return MapStatus::Invalid("chat tool call is incomplete at completion");
            }
            out.push(TransportEvent::FunctionArgsDone {
                call_id,
                name: state.name.clone(),
                arguments: state.arguments.clone(),
            });
        }
        self.terminal = true;
        out.push(TransportEvent::Completed { usage: self.usage.take() });
        MapStatus::Terminal
    }

    fn apply_delta(&mut self, delta: &serde_json::Map<String, Value>, out: &mut Vec<TransportEvent>) -> Option<MapStatus> {
        for (key, value) in delta {
            match key.as_str() {
                "role" => match value {
                    Value::Null => {}
                    Value::String(role) if role == "assistant" => {}
                    _ => return Some(MapStatus::Invalid("chat delta role is not assistant")),
                },
                "content" => match value {
                    Value::Null => {}
                    Value::String(text) => {
                        if !text.is_empty() {
                            if self.finish_reason.is_some() {
                                return Some(MapStatus::Invalid("chat delta content after finish_reason"));
                            }
                            out.push(TransportEvent::TextDelta(text.clone()));
                        }
                    }
                    _ => return Some(MapStatus::Invalid("chat delta content is not a string")),
                },
                "reasoning_content" | "reasoning" => match value {
                    Value::Null => {}
                    Value::String(text) => {
                        if !text.is_empty() {
                            if self.finish_reason.is_some() {
                                return Some(MapStatus::Invalid("chat reasoning delta after finish_reason"));
                            }
                            out.push(TransportEvent::ReasoningDelta(text.clone()));
                        }
                    }
                    _ => return Some(MapStatus::Invalid("chat reasoning delta is not a string")),
                },
                "tool_calls" => match value {
                    Value::Null => {}
                    Value::Array(calls) if calls.is_empty() => {}
                    Value::Array(calls) => {
                        if self.finish_reason.is_some() {
                            return Some(MapStatus::Invalid("chat delta tool_calls after finish_reason"));
                        }
                        if let Some(status) = self.apply_tool_calls(calls, out) {
                            return Some(status);
                        }
                    }
                    _ => return Some(MapStatus::Invalid("chat delta tool_calls is not an array")),
                },
                "function_call" => {
                    if !value.is_null() {
                        return Some(MapStatus::Invalid("chat legacy function_call deltas are not supported"));
                    }
                }
                "refusal" | "audio" => {
                    if !value.is_null() {
                        return Some(MapStatus::Invalid("chat delta carries unsupported non-text output"));
                    }
                }
                _ => {
                    if !value.is_null() {
                        return Some(MapStatus::Invalid("chat delta carries an unsupported field"));
                    }
                }
            }
        }
        None
    }

    fn apply_tool_calls(&mut self, calls: &[Value], out: &mut Vec<TransportEvent>) -> Option<MapStatus> {
        for call in calls {
            let Some(entry) = call.as_object() else {
                return Some(MapStatus::Invalid("chat tool call delta is not an object"));
            };
            if entry
                .keys()
                .any(|key| !matches!(key.as_str(), "index" | "id" | "type" | "function"))
            {
                return Some(MapStatus::Invalid("chat tool call delta carries an unsupported field"));
            }
            let Some(index) = entry.get("index").and_then(Value::as_u64) else {
                return Some(MapStatus::Invalid("chat tool call delta has no non-negative integer index"));
            };
            match entry.get("type") {
                None | Some(Value::Null) => {}
                Some(Value::String(kind)) if kind == "function" => {}
                Some(_) => return Some(MapStatus::Invalid("chat tool call type is not function")),
            }
            let incoming_id = match entry.get("id") {
                None | Some(Value::Null) => None,
                Some(Value::String(id)) if !id.is_empty() => Some(id.as_str()),
                Some(_) => return Some(MapStatus::Invalid("chat tool call id is empty or not a string")),
            };
            let function = match entry.get("function") {
                None | Some(Value::Null) => None,
                Some(Value::Object(function)) => Some(function),
                Some(_) => return Some(MapStatus::Invalid("chat tool call function is not an object")),
            };
            let (incoming_name, incoming_arguments) = match function {
                Some(function) => {
                    if function
                        .keys()
                        .any(|key| !matches!(key.as_str(), "name" | "arguments"))
                    {
                        return Some(MapStatus::Invalid("chat tool call function carries an unsupported field"));
                    }
                    let name = match function.get("name") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(name)) if !name.is_empty() => Some(name.as_str()),
                        Some(_) => {
                            return Some(MapStatus::Invalid(
                                "chat tool call function.name is empty or not a string",
                            ));
                        }
                    };
                    let arguments = match function.get("arguments") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(arguments)) => Some(arguments.as_str()),
                        Some(_) => return Some(MapStatus::Invalid("chat tool call function.arguments is not a string")),
                    };
                    (name, arguments)
                }
                None => (None, None),
            };
            if let Some(id) = incoming_id {
                if let Some(existing) = self.tool_calls.get(&index)
                    && let Some(known) = &existing.call_id
                    && known != id
                {
                    return Some(MapStatus::Invalid("chat tool call id conflicts with its earlier id"));
                }
                if self
                    .tool_calls
                    .iter()
                    .any(|(other, state)| *other != index && state.call_id.as_deref() == Some(id))
                {
                    return Some(MapStatus::Invalid("chat tool call repeats an id used by another index"));
                }
            }
            let state = self.tool_calls.entry(index).or_default();
            if let Some(id) = incoming_id {
                if state.call_id.is_none() {
                    state.call_id = Some(id.to_owned());
                    let pending = state.arguments[state.arguments_emitted..].to_owned();
                    if !pending.is_empty() {
                        state.arguments_emitted = state.arguments.len();
                        out.push(TransportEvent::FunctionArgsDelta {
                            call_id: id.to_owned(),
                            delta: pending,
                        });
                    }
                }
            }
            if let Some(name) = incoming_name {
                if state.name.is_empty() {
                    state.name.push_str(name);
                } else if state.name != name {
                    // The first non-empty name is final. A different later
                    // name is a conflict, never a fragment to concatenate or
                    // a shorter prefix to ignore: fail closed before any
                    // FunctionArgsDone can be emitted.
                    return Some(MapStatus::Invalid(
                        "chat tool call function.name conflicts with its earlier name",
                    ));
                }
            }
            if let Some(arguments) = incoming_arguments {
                state.arguments.push_str(arguments);
                if let Some(call_id) = &state.call_id
                    && !arguments.is_empty()
                {
                    state.arguments_emitted = state.arguments.len();
                    out.push(TransportEvent::FunctionArgsDelta {
                        call_id: call_id.clone(),
                        delta: arguments.to_owned(),
                    });
                }
            }
        }
        None
    }

    /// End-of-file without [DONE]: a stream that already reported a
    /// supported finish_reason completes with the usage received so far.
    pub fn eof(&mut self, out: &mut Vec<TransportEvent>) -> MapStatus {
        if self.terminal {
            return MapStatus::Event;
        }
        if matches!(self.finish_reason.as_deref(), Some("stop" | "tool_calls")) {
            self.complete(out)
        } else {
            MapStatus::Event
        }
    }
}

/// Add Responses-style input_tokens / output_tokens next to the provider's
/// own Chat prompt_tokens / completion_tokens so the host's accounting reads
/// one receipt shape. The provider's keys and details stay intact.
fn normalize_usage(usage: &Value) -> Value {
    let mut out = usage.clone();
    if let Some(map) = out.as_object_mut() {
        if !map.contains_key("input_tokens")
            && let Some(value) = map.get("prompt_tokens").cloned()
        {
            map.insert("input_tokens".to_owned(), value);
        }
        if !map.contains_key("output_tokens")
            && let Some(value) = map.get("completion_tokens").cloned()
        {
            map.insert("output_tokens".to_owned(), value);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Decoder selection for the HTTP pump.
// ---------------------------------------------------------------------------

/// Per-stream decoder. The first JSON frame picks the dialect:
///
/// * a chat.completion.chunk (choices array or a chat.completion* object
///   field, and no Responses type field) -> ChatStreamMapper
/// * anything else, including [DONE] with no prior frame -> the unchanged
///   ResponseMapper
///
/// A Responses stream always carries a string type on its JSON events, so
/// the sniff never reroutes one. No provider or wire configuration has to
/// reach the pump through the HTTP worker.
#[derive(Debug, Default)]
pub enum StreamMapper {
    #[default]
    Undecided,
    Responses(ResponseMapper),
    Chat(ChatStreamMapper),
}

impl StreamMapper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn map(&mut self, frame: &SseFrame, out: &mut Vec<TransportEvent>) -> MapStatus {
        if matches!(self, Self::Undecided) {
            *self = if looks_like_chat_frame(frame) {
                Self::Chat(ChatStreamMapper::new())
            } else {
                Self::Responses(ResponseMapper::new())
            };
        }
        match self {
            Self::Responses(mapper) => mapper.map(frame, out),
            Self::Chat(mapper) => mapper.map(frame, out),
            Self::Undecided => unreachable!("a decoder was just selected"),
        }
    }

    /// At EOF: let the selected decoder decide whether a terminal event is
    /// still due (Chat after finish_reason: "stop"). Responses never emits
    /// anything here, preserving its "closed before completion" failure.
    pub fn eof(&mut self, out: &mut Vec<TransportEvent>) -> MapStatus {
        match self {
            Self::Chat(mapper) => mapper.eof(out),
            _ => MapStatus::Event,
        }
    }

    /// Frames per resolved name for PumpReport.
    pub fn counts(&self) -> BTreeMap<String, u64> {
        match self {
            Self::Responses(mapper) => mapper.counts().clone(),
            Self::Chat(mapper) => mapper.counts().clone(),
            Self::Undecided => BTreeMap::new(),
        }
    }
}

fn looks_like_chat_frame(frame: &SseFrame) -> bool {
    let data = frame.data.trim();
    if data == "[DONE]" {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.get("type").and_then(Value::as_str).is_some() {
        return false;
    }
    if object.get("choices").is_some_and(Value::is_array) {
        return true;
    }
    object
        .get("object")
        .and_then(Value::as_str)
        .is_some_and(|object| object.starts_with("chat.completion"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{ModelRequest, ProviderConfig, build_body};

    #[test]
    fn responses_wire_adapter_encode_reaches_the_original_typed_encoder() {
        let provider = ProviderConfig::deepseek_official();
        let mut request = ModelRequest::text("deepseek-flash", "deepseek-official", "hi");
        request.instructions = Some("instructions text".into());
        request.effort = Some("low".into());
        request.max_output = Some(12);
        let wire = WireRequest {
            model: &request.model,
            input: &request.input,
            instructions: request.instructions.as_deref(),
            max_output_tokens: request.max_output,
            effort: request.effort.as_deref(),
            tools: None,
            tool_choice: None,
            stream: true,
        };
        let via_adapter = ResponsesWire.encode(&wire, None).expect("responses adapter encodes");
        let via_build_body = serde_json::to_string(&build_body(&provider, &request).unwrap()).unwrap();
        assert_eq!(via_adapter, via_build_body, "the Responses adapter path keeps the original bytes");
        assert!(ResponsesWire.accepts_prepared_images());
        assert!(ResponsesWire.sends_tools(&provider));
    }

    #[test]
    fn chat_wire_refuses_a_prepared_slot_dispatch_instead_of_writing_empty_urls() {
        let mut slots = ImageSlots::new(0);
        slots.urls.push(crate::transport::dispatch::Slot {
            part: 1,
            url: Box::new("data:image/png;base64,AAAA".to_owned()),
            origin: None,
        });
        let input = &[];
        let wire = WireRequest::new("m", input);
        let error = ChatCompletionsWire
            .encode(&wire, Some(PreparedImages::new(&slots)))
            .expect_err("slots are refused for the Chat wire");
        assert!(matches!(error, TransportError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("prepared image slots"), "{error}");
        assert!(!ChatCompletionsWire.accepts_prepared_images());
        let provider = ProviderConfig { wire: Wire::chat_completions(), ..ProviderConfig::deepseek_official() };
        assert!(ChatCompletionsWire.sends_tools(&provider));
        let disabled = ProviderConfig { send_tools: false, ..provider };
        assert!(!ChatCompletionsWire.sends_tools(&disabled));
    }
}
