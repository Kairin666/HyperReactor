//! Trusted, explicitly enabled local AnyMatching operator control plane.
//!
//! The live `hr-host` process owns the Host and its `AnyTaskOperator` capability.
//! This module adds nothing to the model tool registry and exposes no Host
//! method to a model or page. When the binary is not explicitly configured
//! with an operator port, token file and actor, no socket is bound and no
//! operator route or runtime exists.
//!
//! The optional transport is a native HTTP/1.1 JSON endpoint bound only to
//! `127.0.0.1`. Network threads only read bounded bytes and hand them to the
//! Host control thread. The control thread alone holds the operator capability
//! minted with `Host::authorize_any_task_operator`, checks the operator token,
//! validates the closed request schema, and invokes the existing Host
//! lifecycle methods. Rejections are returned as fixed JSON codes and are
//! recorded on the existing event bus without a second ledger. Tokens, raw
//! authorization headers and request bodies are never logged or put in events.

use crate::host::Host;
use crate::host::any_lifecycle::{AnyTaskDecision, AnyTaskOperator, AnyTaskRefusal};
use crate::obs::EventKind;
use crate::targets::{QuarantineReason, Resolution, TaskKey};
use crate::tracking::Identity;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The only request target served by the optional operator listener.
pub const OPERATOR_PATH: &str = "/operator/v1";
/// Operator tokens are provisioned as high-entropy local secrets, never argv.
pub const MIN_OPERATOR_TOKEN_BYTES: usize = 32;
pub const MAX_OPERATOR_TOKEN_BYTES: usize = 512;
pub const MAX_OPERATOR_TOKEN_FILE_BYTES: u64 = 1024;
/// Maximum JSON request body; the accepted commands are much smaller.
pub const MAX_OPERATOR_BODY_BYTES: usize = 2048;
const MAX_OPERATOR_REQUEST_LINE_BYTES: usize = 2048;
const MAX_OPERATOR_HEADER_BYTES: usize = 4096;
const MAX_OPERATOR_HEADERS: usize = 32;
const MAX_OPERATOR_CONNECTIONS: usize = 16;
const MAX_OPERATOR_PENDING: usize = 32;
const OPERATOR_IO_TIMEOUT: Duration = Duration::from_secs(3);
const OPERATOR_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Why the explicit operator runtime could not be created. No variant ever
/// contains token bytes or a token file body.
#[derive(Debug)]
pub enum OperatorStartError {
    InvalidToken,
    InvalidTokenFile(&'static str),
    InvalidActor,
    Bind(String),
}

impl fmt::Display for OperatorStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToken => f.write_str("operator token must be a bounded high-entropy printable ASCII secret"),
            Self::InvalidTokenFile(reason) => f.write_str(reason),
            Self::InvalidActor => f.write_str("operator actor is not a bounded ASCII audit token"),
            Self::Bind(error) => write!(f, "cannot bind the loopback operator endpoint: {error}"),
        }
    }
}

impl std::error::Error for OperatorStartError {}

fn valid_operator_token(token: &[u8]) -> bool {
    (MIN_OPERATOR_TOKEN_BYTES..=MAX_OPERATOR_TOKEN_BYTES).contains(&token.len())
        && token.iter().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(*byte, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
        })
}

/// Read a locally provisioned secret from a regular file of bounded size.
/// Only trailing CR/LF line endings are stripped. The bytes stay in memory
/// for constant-time comparison and are never printed, logged or audited.
pub fn read_operator_token_file(path: &Path) -> Result<Vec<u8>, OperatorStartError> {
    let file = std::fs::File::open(path)
        .map_err(|_| OperatorStartError::InvalidTokenFile("the operator token file cannot be opened"))?;
    let metadata = file
        .metadata()
        .map_err(|_| OperatorStartError::InvalidTokenFile("the operator token file metadata cannot be read"))?;
    if !metadata.is_file() || metadata.len() > MAX_OPERATOR_TOKEN_FILE_BYTES {
        return Err(OperatorStartError::InvalidTokenFile(
            "the operator token must be a regular file no larger than 1024 bytes",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_OPERATOR_TOKEN_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| OperatorStartError::InvalidTokenFile("the operator token file cannot be read"))?;
    if bytes.len() as u64 > MAX_OPERATOR_TOKEN_FILE_BYTES {
        return Err(OperatorStartError::InvalidTokenFile(
            "the operator token must be a regular file no larger than 1024 bytes",
        ));
    }
    while bytes.last().is_some_and(|byte| *byte == b'\n' || *byte == b'\r') {
        bytes.pop();
    }
    if !valid_operator_token(&bytes) {
        return Err(OperatorStartError::InvalidToken);
    }
    Ok(bytes)
}

/// A loopback-only operator endpoint plus the capability used by the control
/// thread. It is intentionally not created by `Host` or `HostConfig`; the live
/// binary constructs it only after an explicit complete CLI opt-in.
pub struct OperatorRuntime {
    operator: AnyTaskOperator,
    token: Vec<u8>,
    server: OperatorServer,
}

impl OperatorRuntime {
    /// Mint the capability for this Host and bind `127.0.0.1:<port>`. Port 0
    /// asks the operating system for a free port, which is useful for local
    /// harnesses. This is called on the Host control thread.
    pub fn start(
        host: &mut Host,
        actor: &str,
        token: Vec<u8>,
        port: u16,
    ) -> Result<Self, OperatorStartError> {
        if !valid_operator_token(&token) {
            return Err(OperatorStartError::InvalidToken);
        }
        let operator = host
            .authorize_any_task_operator(actor)
            .map_err(|_| OperatorStartError::InvalidActor)?;
        let server = match OperatorServer::bind(port, host.stop_handle()) {
            Ok(server) => server,
            Err(error) => {
                let _ = host.revoke_any_task_operator(&operator);
                return Err(OperatorStartError::Bind(error.to_string()));
            }
        };
        Ok(Self {
            operator,
            token,
            server,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    /// The non-secret endpoint printed by `hr-host` when the plane is enabled.
    pub fn endpoint(&self) -> String {
        format!("http://{}{}", self.local_addr(), OPERATOR_PATH)
    }

    pub fn actor(&self) -> &str {
        self.operator.actor()
    }

    /// Handle all completed reads on this Host pass. Only this method touches
    /// the capability and the Host; it must be called by the control thread.
    /// Returns how many pending requests were answered.
    pub fn poll(&mut self, host: &mut Host, now: u64) -> usize {
        let pending = self.server.take_pending();
        let mut handled = 0;
        for item in pending {
            let response = self.handle(host, item.request, now);
            let _ = item.reply.send(response);
            handled += 1;
        }
        handled
    }

    /// Close the listener and revoke this runtime's Host capability. The
    /// caller should then drop the runtime; repeated shutdown is harmless.
    pub fn shutdown(&mut self, host: &mut Host) {
        self.server.shutdown();
        let _ = host.revoke_any_task_operator(&self.operator);
        self.token.fill(0);
    }

    fn handle(&mut self, host: &mut Host, request: OperatorWireRequest, now: u64) -> OperatorResponse {
        if request.method != "POST" {
            return self.refuse(host, now, "unknown", "MethodNotAllowed", false, None, 405);
        }
        if request.target != OPERATOR_PATH {
            return self.refuse(host, now, "unknown", "NotFound", false, None, 404);
        }
        let host_headers: Vec<&str> = request
            .headers
            .iter()
            .filter(|(name, _)| name == "host")
            .map(|(_, value)| value.as_str())
            .collect();
        let Some(host_header) = single_value(&host_headers) else {
            return self.refuse(host, now, "unknown", "InvalidHost", false, None, 400);
        };
        if !operator_host_allowed(host_header, self.local_addr().port()) {
            return self.refuse(host, now, "unknown", "ForbiddenHost", false, None, 403);
        }
        // This is a native-only endpoint. Browsers always attach Origin on
        // cross-origin traffic; any browser-originated request is refused,
        // including a loopback origin, rather than relying on CORS preflight.
        if request.headers.iter().any(|(name, _)| name == "origin") {
            return self.refuse(host, now, "unknown", "OriginNotAllowed", false, None, 403);
        }
        let operator_headers: Vec<&str> = request
            .headers
            .iter()
            .filter(|(name, _)| name == "x-hrt-operator")
            .map(|(_, value)| value.as_str())
            .collect();
        if single_value(&operator_headers) != Some("1") {
            return self.refuse(host, now, "unknown", "ForbiddenOperatorHeader", false, None, 403);
        }
        let auth_headers: Vec<&str> = request
            .headers
            .iter()
            .filter(|(name, _)| name == "authorization")
            .map(|(_, value)| value.as_str())
            .collect();
        let supplied = single_value(&auth_headers).and_then(|value| value.strip_prefix("Bearer "));
        let authorized = supplied.is_some_and(|value| constant_time_token_eq(&self.token, value.as_bytes()));
        if !authorized {
            return self.refuse(host, now, "unknown", "Unauthorized", false, None, 401);
        }
        let Some(command) = parse_operator_command(&request.body) else {
            return self.refuse(host, now, "unknown", "InvalidRequest", true, None, 400);
        };
        let operation = command.operation();
        match command {
            OperatorCommand::List => {
                let entries: Vec<Value> = host
                    .any_quarantined()
                    .into_iter()
                    .map(|(task, member)| {
                        json!({
                            "task_scope": task.scope,
                            "task_id": task.id,
                            "member_namespace": member.id.namespace,
                            "member_object": member.id.object,
                            "member_generation": member.id.generation,
                            "quarantine_reason": reason_name(member.reason),
                            "since_us": member.since_us,
                        })
                    })
                    .collect();
                let count = entries.len();
                self.emit_access(host, now, "list", None, None);
                response_json(200, &json!({"ok": true, "operation": "list", "count": count, "entries": entries}))
            }
            OperatorCommand::Stats { task } => {
                let stats = host.any_task_stats(task);
                if stats.consumed == 0
                    && stats.quarantined == 0
                    && stats.held == 0
                    && stats.last_active_us.is_none()
                {
                    return self.refuse(host, now, "stats", "UnknownTask", true, Some(task), 404);
                }
                self.emit_access(host, now, "stats", Some(task), None);
                response_json(
                    200,
                    &json!({
                        "ok": true,
                        "operation": "stats",
                        "task_scope": task.scope,
                        "task_id": task.id,
                        "stats": {
                            "consumed": stats.consumed,
                            "quarantined": stats.quarantined,
                            "held": stats.held,
                            "last_active_us": stats.last_active_us,
                        },
                    }),
                )
            }
            OperatorCommand::Confirm { task } => {
                let decision = match host.any_task_confirm(&self.operator, task, now) {
                    Ok(decision) => decision,
                    Err(refusal) => {
                        return self.refuse(host, now, "confirm", refusal_name(refusal), true, Some(task), refusal_status(refusal));
                    }
                };
                let (name, body) = match decision {
                    AnyTaskDecision::Confirmed { consumed } => (
                        "Confirmed",
                        json!({
                            "ok": true,
                            "operation": "confirm",
                            "decision": "Confirmed",
                            "task_scope": task.scope,
                            "task_id": task.id,
                            "consumed": consumed,
                        }),
                    ),
                    _ => {
                        return self.refuse(host, now, "confirm", "UnexpectedDecision", true, Some(task), 500);
                    }
                };
                self.emit_access(host, now, "confirm", Some(task), Some(name));
                response_json(200, &body)
            }
            OperatorCommand::Release { task } => {
                let decision = match host.any_task_release(&self.operator, task, now) {
                    Ok(decision) => decision,
                    Err(refusal) => {
                        return self.refuse(host, now, "release", refusal_name(refusal), true, Some(task), refusal_status(refusal));
                    }
                };
                let (name, body) = match decision {
                    AnyTaskDecision::Released { consumed, quarantined } => (
                        "Released",
                        json!({
                            "ok": true,
                            "operation": "release",
                            "decision": "Released",
                            "task_scope": task.scope,
                            "task_id": task.id,
                            "consumed": consumed,
                            "quarantined": quarantined,
                        }),
                    ),
                    _ => {
                        return self.refuse(host, now, "release", "UnexpectedDecision", true, Some(task), 500);
                    }
                };
                self.emit_access(host, now, "release", Some(task), Some(name));
                response_json(200, &body)
            }
            OperatorCommand::Resolve { task, member, resolution } => {
                let decision = match host.any_task_resolve_quarantine(&self.operator, task, member, resolution, now) {
                    Ok(decision) => decision,
                    Err(refusal) => {
                        return self.refuse(host, now, "resolve", refusal_name(refusal), true, Some(task), refusal_status(refusal));
                    }
                };
                let (name, body) = match decision {
                    AnyTaskDecision::QuarantineResolved { resolution } => (
                        "QuarantineResolved",
                        json!({
                            "ok": true,
                            "operation": "resolve",
                            "decision": "QuarantineResolved",
                            "task_scope": task.scope,
                            "task_id": task.id,
                            "member_namespace": member.namespace,
                            "member_object": member.object,
                            "member_generation": member.generation,
                            "resolution": resolution_name(resolution),
                        }),
                    ),
                    _ => {
                        return self.refuse(host, now, "resolve", "UnexpectedDecision", true, Some(task), 500);
                    }
                };
                self.emit_access(host, now, "resolve", Some(task), Some(name));
                response_json(200, &body)
            }
        }
    }

    fn emit_access(&self, host: &mut Host, now: u64, operation: &'static str, task: Option<TaskKey>, decision: Option<&'static str>) {
        let mut data = json!({
            "actor": self.operator.actor(),
            "operation": operation,
            "result": "ok",
        });
        if let Some(task) = task {
            data["task_scope"] = json!(task.scope);
            data["task_id"] = json!(task.id);
        }
        if let Some(decision) = decision {
            data["decision"] = json!(decision);
        }
        host.bus().emit(now, EventKind::Other("operator.access".to_owned()), None, None, data);
    }

    #[allow(clippy::too_many_arguments)]
    fn refuse(&self, host: &mut Host, now: u64, operation: &'static str, reason: &'static str, authenticated: bool, task: Option<TaskKey>, status: u16) -> OperatorResponse {
        let mut data = json!({
            "operation": operation,
            "reason": reason,
            "authenticated": authenticated,
        });
        if authenticated {
            data["actor"] = json!(self.operator.actor());
        }
        if let Some(task) = task {
            data["task_scope"] = json!(task.scope);
            data["task_id"] = json!(task.id);
        }
        host.bus().emit(now, EventKind::Other("operator.refused".to_owned()), None, None, data);
        response_json(status, &json!({"ok": false, "operation": operation, "error": reason}))
    }
}

impl Drop for OperatorRuntime {
    fn drop(&mut self) {
        self.server.shutdown();
        self.token.fill(0);
    }
}

fn constant_time_token_eq(expected: &[u8], supplied: &[u8]) -> bool {
    let mut different = expected.len() ^ supplied.len();
    let count = expected.len().max(supplied.len());
    for index in 0..count {
        let left = expected.get(index).copied().unwrap_or(0);
        let right = supplied.get(index).copied().unwrap_or(0);
        different |= usize::from(left ^ right);
    }
    different == 0
}

fn single_value<'a>(values: &[&'a str]) -> Option<&'a str> {
    let mut values = values.iter().copied();
    let first = values.next()?;
    if values.next().is_some() {
        None
    } else {
        Some(first)
    }
}

fn operator_host_allowed(host: &str, port: u16) -> bool {
    let (name, port_part) = match host.rsplit_once(':') {
        Some((name, port_part)) => (name, Some(port_part)),
        None => (host, None),
    };
    if name.eq_ignore_ascii_case("127.0.0.1") || name.eq_ignore_ascii_case("localhost") {
        match port_part {
            Some(value) => value.parse::<u16>().is_ok_and(|given| given == port),
            None => port == 80,
        }
    } else {
        false
    }
}

fn reason_name(reason: QuarantineReason) -> &'static str {
    match reason {
        QuarantineReason::Uncertain => "uncertain",
        QuarantineReason::SuccessWithoutDeviceSuccess => "success_without_device_success",
        QuarantineReason::NoDeviceReport => "no_device_report",
        QuarantineReason::Unconfirmed => "unconfirmed",
    }
}

fn resolution_name(resolution: Resolution) -> &'static str {
    match resolution {
        Resolution::Consumed => "consumed",
        Resolution::Released => "released",
    }
}

fn refusal_name(refusal: AnyTaskRefusal) -> &'static str {
    match refusal {
        AnyTaskRefusal::Unauthorized => "Unauthorized",
        AnyTaskRefusal::InvalidActor => "InvalidActor",
        AnyTaskRefusal::NoActiveSet => "NoActiveSet",
        AnyTaskRefusal::InFlight => "InFlight",
        AnyTaskRefusal::Quarantined => "Quarantined",
        AnyTaskRefusal::NothingToConfirm => "NothingToConfirm",
        AnyTaskRefusal::NothingToRelease => "NothingToRelease",
        AnyTaskRefusal::NotQuarantined => "NotQuarantined",
    }
}

fn refusal_status(refusal: AnyTaskRefusal) -> u16 {
    match refusal {
        AnyTaskRefusal::Unauthorized => 401,
        AnyTaskRefusal::InvalidActor => 400,
        AnyTaskRefusal::NoActiveSet => 404,
        AnyTaskRefusal::InFlight
        | AnyTaskRefusal::Quarantined
        | AnyTaskRefusal::NothingToConfirm
        | AnyTaskRefusal::NothingToRelease
        | AnyTaskRefusal::NotQuarantined => 409,
    }
}

enum OperatorCommand {
    List,
    Stats { task: TaskKey },
    Confirm { task: TaskKey },
    Release { task: TaskKey },
    Resolve { task: TaskKey, member: Identity, resolution: Resolution },
}

impl OperatorCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Stats { .. } => "stats",
            Self::Confirm { .. } => "confirm",
            Self::Release { .. } => "release",
            Self::Resolve { .. } => "resolve",
        }
    }
}

fn exact_fields(object: &Map<String, Value>, names: &[&'static str]) -> bool {
    object.len() == names.len() && names.iter().all(|name| object.contains_key(*name))
}

fn field_u64(object: &Map<String, Value>, name: &'static str) -> Option<u64> {
    object.get(name)?.as_u64()
}

fn task_from(object: &Map<String, Value>) -> Option<TaskKey> {
    Some(TaskKey {
        scope: field_u64(object, "task_scope")?,
        id: field_u64(object, "task_id")?,
    })
}

fn parse_operator_command(body: &[u8]) -> Option<OperatorCommand> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object()?;
    let operation = object.get("op")?.as_str()?;
    match operation {
        "list" => {
            exact_fields(object, &["op"]).then_some(OperatorCommand::List)
        }
        "stats" => {
            exact_fields(object, &["op", "task_scope", "task_id"])
                .then(|| task_from(object).map(|task| OperatorCommand::Stats { task }))
                .flatten()
        }
        "confirm" => {
            exact_fields(object, &["op", "task_scope", "task_id"])
                .then(|| task_from(object).map(|task| OperatorCommand::Confirm { task }))
                .flatten()
        }
        "release" => {
            exact_fields(object, &["op", "task_scope", "task_id"])
                .then(|| task_from(object).map(|task| OperatorCommand::Release { task }))
                .flatten()
        }
        "resolve" => {
            if !exact_fields(object, &["op", "task_scope", "task_id", "member_namespace", "member_object", "member_generation", "resolution"]) {
                return None;
            }
            let task = task_from(object)?;
            let member = Identity {
                namespace: field_u64(object, "member_namespace")?,
                object: field_u64(object, "member_object")?,
                generation: field_u64(object, "member_generation")?,
            };
            let resolution = match object.get("resolution")?.as_str()? {
                "released" => Resolution::Released,
                "consumed" => Resolution::Consumed,
                _ => return None,
            };
            Some(OperatorCommand::Resolve { task, member, resolution })
        }
        _ => None,
    }
}

#[derive(Clone)]
struct OperatorResponse {
    status: u16,
    body: Vec<u8>,
}

fn response_json(status: u16, value: &Value) -> OperatorResponse {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| br#"{"ok":false,"error":"SerializationFailed"}"#.to_vec());
    OperatorResponse { status, body }
}

fn unavailable_response() -> OperatorResponse {
    OperatorResponse {
        status: 503,
        body: br#"{"ok":false,"error":"OperatorUnavailable"}"#.to_vec(),
    }
}

struct OperatorWireRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct OperatorPending {
    request: OperatorWireRequest,
    reply: mpsc::SyncSender<OperatorResponse>,
}

struct OperatorShared {
    pending: Mutex<VecDeque<OperatorPending>>,
    stop: AtomicBool,
    active: AtomicUsize,
    wake: crate::host::StopHandle,
}

impl OperatorShared {
    fn submit(&self, pending: OperatorPending) -> Result<(), OperatorPending> {
        if self.stop.load(Ordering::Acquire) {
            return Err(pending);
        }
        let mut queue = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.len() >= MAX_OPERATOR_PENDING {
            return Err(pending);
        }
        queue.push_back(pending);
        drop(queue);
        self.wake.wake();
        Ok(())
    }

    fn take_pending(&self) -> Vec<OperatorPending> {
        let mut queue = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *queue).into_iter().collect()
    }

    fn drain_unavailable(&self) {
        for pending in self.take_pending() {
            let _ = pending.reply.send(unavailable_response());
        }
    }
}

struct OperatorServer {
    shared: Arc<OperatorShared>,
    address: SocketAddr,
    accept: Option<JoinHandle<()>>,
}

impl OperatorServer {
    fn bind(port: u16, wake: crate::host::StopHandle) -> std::io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let shared = Arc::new(OperatorShared {
            pending: Mutex::new(VecDeque::new()),
            stop: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            wake,
        });
        let loop_shared = shared.clone();
        let accept = thread::Builder::new()
            .name("hrt-operator-accept".to_owned())
            .spawn(move || accept_loop(listener, loop_shared))?;
        Ok(Self { shared, address, accept: Some(accept) })
    }

    fn local_addr(&self) -> SocketAddr {
        self.address
    }

    fn take_pending(&self) -> Vec<OperatorPending> {
        self.shared.take_pending()
    }

    fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.drain_unavailable();
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        self.shared.drain_unavailable();
    }
}

impl Drop for OperatorServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ConnectionSlot {
    shared: Arc<OperatorShared>,
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.shared.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<OperatorShared>) {
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                if !peer.ip().is_loopback() {
                    let mut stream = stream;
                    let _ = write_json_response(&mut stream, 403, &json!({"ok": false, "error": "ForbiddenPeer"}));
                    continue;
                }
                let previous = shared.active.fetch_add(1, Ordering::AcqRel);
                if previous >= MAX_OPERATOR_CONNECTIONS {
                    shared.active.fetch_sub(1, Ordering::AcqRel);
                    let mut stream = stream;
                    let _ = write_json_response(&mut stream, 503, &json!({"ok": false, "error": "OperatorBusy"}));
                    continue;
                }
                let connection_shared = shared.clone();
                let spawned = thread::Builder::new()
                    .name("hrt-operator-conn".to_owned())
                    .spawn(move || serve_operator_connection(stream, connection_shared));
                if spawned.is_err() {
                    shared.active.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

enum BoundedLine {
    Eof,
    TooLong,
    Bytes(Vec<u8>),
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max: usize) -> std::io::Result<BoundedLine> {
    let mut line: Vec<u8> = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if line.is_empty() { BoundedLine::Eof } else { BoundedLine::Bytes(line) });
        }
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        if line.len() + take > max {
            return Ok(BoundedLine::TooLong);
        }
        let complete = available[take - 1] == b'\n';
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if complete {
            return Ok(BoundedLine::Bytes(line));
        }
    }
}

fn set_read_deadline(stream: &TcpStream, deadline: Instant) -> bool {
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return false;
    };
    if remaining.is_zero() {
        return false;
    }
    stream.set_read_timeout(Some(remaining)).is_ok()
}

fn parse_content_length(headers: &[(String, String)]) -> Option<usize> {
    if headers.iter().any(|(name, _)| name == "transfer-encoding") {
        return None;
    }
    let mut values = headers
        .iter()
        .filter(|(name, _)| name == "content-length")
        .map(|(_, value)| value.as_str());
    let raw = values.next()?;
    if values.next().is_some() || raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok()
}

fn serve_operator_connection(stream: TcpStream, shared: Arc<OperatorShared>) {
    let _slot = ConnectionSlot { shared: shared.clone() };
    let mut stream = stream;
    let _ = stream.set_write_timeout(Some(OPERATOR_IO_TIMEOUT));
    let deadline = Instant::now() + OPERATOR_IO_TIMEOUT;
    let Ok(reader_stream) = stream.try_clone() else { return; };
    let mut reader = BufReader::new(reader_stream);
    let request_line = loop {
        if !set_read_deadline(&stream, deadline) {
            let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
            return;
        }
        match read_bounded_line(&mut reader, MAX_OPERATOR_REQUEST_LINE_BYTES) {
            Ok(BoundedLine::Eof) => return,
            Ok(BoundedLine::TooLong) => {
                let _ = write_json_response(&mut stream, 414, &json!({"ok": false, "error": "RequestLineTooLong"}));
                return;
            }
            Ok(BoundedLine::Bytes(bytes)) => break bytes,
            Err(_) => {
                let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
                return;
            }
        }
    };
    let Ok(request_line) = String::from_utf8(request_line) else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    let mut parts = request_line.trim_end_matches(['\r', '\n']).split(' ');
    let Some(method) = parts.next().filter(|value| !value.is_empty()) else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    let Some(target) = parts.next().filter(|value| !value.is_empty()) else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    let Some(version) = parts.next() else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    if parts.next().is_some() || !(version == "HTTP/1.1" || version == "HTTP/1.0") {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    let method = method.to_owned();
    let target = target.to_owned();
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut header_bytes = request_line.len();
    loop {
        if !set_read_deadline(&stream, deadline) {
            let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
            return;
        }
        match read_bounded_line(&mut reader, MAX_OPERATOR_HEADER_BYTES) {
            Ok(BoundedLine::TooLong) => {
                let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "HeadersTooLarge"}));
                return;
            }
            Ok(BoundedLine::Eof) => {
                let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
                return;
            }
            Ok(BoundedLine::Bytes(bytes)) => {
                header_bytes += bytes.len();
                if header_bytes > MAX_OPERATOR_HEADER_BYTES || headers.len() >= MAX_OPERATOR_HEADERS {
                    let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "HeadersTooLarge"}));
                    return;
                }
                let Ok(line) = String::from_utf8(bytes) else {
                    let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
                    return;
                };
                let line = line.trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    break;
                }
                let Some((name, value)) = line.split_once(':') else {
                    let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
                    return;
                };
                let name = name.trim().to_ascii_lowercase();
                let value = value.trim().to_owned();
                if name.is_empty()
                    || !name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_'))
                    || value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
                {
                    let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
                    return;
                }
                headers.push((name, value));
            }
            Err(_) => {
                let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
                return;
            }
        }
    }
    let Some(content_length) = parse_content_length(&headers) else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "InvalidContentLength"}));
        return;
    };
    if content_length > MAX_OPERATOR_BODY_BYTES {
        // Drain a bounded prefix of the declared body before closing so a
        // normal client that already wrote a small oversized request can read
        // this 413 instead of seeing a reset because bytes were left unread.
        let mut remaining = content_length.min(MAX_OPERATOR_BODY_BYTES + 4096);
        let mut scratch = [0u8; 512];
        while remaining > 0 {
            if !set_read_deadline(&stream, deadline) { break; }
            let wanted = remaining.min(scratch.len());
            match reader.read(&mut scratch[..wanted]) {
                Ok(0) | Err(_) => break,
                Ok(read) => remaining -= read,
            }
        }
        let _ = write_json_response(&mut stream, 413, &json!({"ok": false, "error": "BodyTooLarge"}));
        return;
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        if !set_read_deadline(&stream, deadline) || reader.read_exact(&mut body).is_err() {
            let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
            return;
        }
    }
    if Instant::now() >= deadline {
        let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
        return;
    }
    let (reply, receiver) = mpsc::sync_channel::<OperatorResponse>(1);
    let pending = OperatorPending {
        request: OperatorWireRequest { method, target, headers, body },
        reply,
    };
    if shared.submit(pending).is_err() {
        let _ = write_json_response(&mut stream, 503, &json!({"ok": false, "error": "OperatorBusy"}));
        return;
    }
    match receiver.recv_timeout(OPERATOR_REPLY_TIMEOUT) {
        Ok(response) => {
            let _ = write_operator_response(&mut stream, &response);
        }
        Err(_) => {
            let _ = write_json_response(&mut stream, 503, &json!({"ok": false, "error": "OperatorUnavailable"}));
        }
    }
}

fn write_json_response(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| br#"{"ok":false}"#.to_vec());
    write_operator_response(stream, &OperatorResponse { status, body })
}

fn write_operator_response(stream: &mut TcpStream, response: &OperatorResponse) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        503 => "Service Unavailable",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        response.status,
        reason,
        response.body.len(),
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}
