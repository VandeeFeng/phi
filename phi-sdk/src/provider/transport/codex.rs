use super::{ProviderTransport, ResponseLimit, ResponseScope};
use crate::provider::{error, generation};
use bytes::Bytes;
use futures::{FutureExt, StreamExt};
use rig::http_client::{self, NoBody, Request, Response};
use rig::ws_client::{BoxedWebSocketConnection, ConnectOptions, Frame, WebSocketClientExt};
use serde_json::Value;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

impl ProviderTransport {
    pub(in crate::provider) fn codex() -> Self {
        let client = reqwest::Client::builder()
            .read_timeout(RESPONSE_IDLE_TIMEOUT)
            .build()
            .expect("build Codex HTTP client");
        Self {
            client,
            codex: Some(CodexTransport::default()),
            http_retries: 0,
        }
    }
}

const CODEX_WEBSOCKET_BETA: &str = "responses_websockets=2026-02-06";
const SSE_COMPRESSION_LEVEL: i32 = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IDLE_FRAMES: usize = 8;
const RESPONSE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const IDLE_TTL: Duration = Duration::from_secs(300);
const MAX_AGE: Duration = Duration::from_secs(2700);
const MESSAGE_TOO_BIG: u16 = 1009;
const RESPONSE_DONE: &str = "response.done";
const RESPONSE_COMPLETED: &str = "response.completed";

enum Terminal {
    Completed,
    Incomplete,
}

fn normalize_terminal(event: &mut Value) -> Option<Terminal> {
    match event["type"].as_str()? {
        RESPONSE_DONE => {
            event["type"] = RESPONSE_COMPLETED.into();
            Some(Terminal::Completed)
        }
        RESPONSE_COMPLETED => Some(Terminal::Completed),
        "response.incomplete" => Some(Terminal::Incomplete),
        _ => None,
    }
}

fn normalize_codex_sse(response: http_client::StreamingResponse) -> http_client::StreamingResponse {
    use http_client::framing::Framing;

    // Rig's Responses decoder does not recognize the Codex `response.done` alias.
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(http::header::CONTENT_LENGTH);
    let mut framer = Framing::Sse.framer().unwrap();
    let body = body.flat_map(move |chunk| {
        let mut output = Vec::new();
        let result = chunk.and_then(|chunk| {
            for frame in framer.push(&chunk) {
                let frame = frame.map_err(http_client::Error::permanent)?;
                let payload = frame.as_str();
                let normalized = serde_json::from_str::<Value>(&payload)
                    .ok()
                    .filter(|event| event["type"] == RESPONSE_DONE)
                    .map(|mut event| {
                        normalize_terminal(&mut event);
                        event.to_string()
                    });
                for line in normalized.as_deref().unwrap_or(&payload).split('\n') {
                    output.extend_from_slice(b"data: ");
                    output.extend_from_slice(line.as_bytes());
                    output.push(b'\n');
                }
                output.push(b'\n');
            }
            Ok(())
        });
        futures::stream::iter(
            (!output.is_empty())
                .then(|| Ok(Bytes::from(output)))
                .into_iter()
                .chain(result.err().map(Err)),
        )
    });
    Response::from_parts(parts, Box::pin(body))
}

#[derive(Clone, Default)]
pub(super) struct CodexTransport(Arc<State>);

struct State {
    cached: Mutex<Option<Cached>>,
    fallback: AtomicBool,
    busy: AtomicBool,
    request_id: String,
}

impl Default for State {
    fn default() -> Self {
        Self {
            cached: Mutex::new(None),
            fallback: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            request_id: uuid::Uuid::new_v4().to_string(),
        }
    }
}

struct SocketLease {
    state: Arc<State>,
    primary: bool,
}

impl SocketLease {
    async fn finish(self, mut cached: Cached, response: &Value, terminal: Terminal) {
        if !self.primary {
            let _ = cached.socket.close(None).await;
            return;
        }
        cached.response_id = response["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        cached.replay_items = match (terminal, &cached.response_id, cached.body["model"].as_str()) {
            (Terminal::Completed, Some(_), Some(model)) => {
                generation::codex_replay_items(model, response)
            }
            _ => None,
        };
        cached.idle = Instant::now();
        *self.state.cached.lock().unwrap() = Some(cached);
        let state = Arc::downgrade(&self.state);
        tokio::spawn(async move {
            tokio::time::sleep(IDLE_TTL).await;
            if let Some(state) = state.upgrade() {
                let expired = {
                    let mut cached = state.cached.lock().unwrap();
                    if cached
                        .as_ref()
                        .is_some_and(|entry| entry.idle.elapsed() >= IDLE_TTL)
                    {
                        cached.take()
                    } else {
                        None
                    }
                };
                if let Some(mut expired) = expired {
                    let _ = expired.socket.close(None).await;
                }
            }
        });
    }
}

impl Drop for SocketLease {
    fn drop(&mut self) {
        if self.primary {
            self.state.busy.store(false, Ordering::Release);
        }
    }
}

struct Cached {
    socket: BoxedWebSocketConnection,
    created: Instant,
    idle: Instant,
    headers: http::HeaderMap,
    uri: String,
    body: Value,
    response_id: Option<String>,
    replay_items: Option<Vec<Value>>,
}

impl Cached {
    fn is_previous_done(&self, event: &Value) -> bool {
        event["type"] == RESPONSE_DONE
            && self
                .response_id
                .as_deref()
                .is_some_and(|id| event["response"]["id"] == id)
    }

    fn check_idle(&mut self, scope: Option<&ResponseScope>) -> http_client::Result<bool> {
        // Only consume frames already available before sending a new request.
        for _ in 0..MAX_IDLE_FRAMES {
            let payload = match self.socket.recv().now_or_never() {
                None => return Ok(true),
                Some(Ok(Some(Frame::Text(text)))) => Bytes::from(text),
                Some(Ok(Some(Frame::Binary(bytes)))) => bytes,
                // Tungstenite queues its own reply on receipt of a ping.
                Some(Ok(Some(Frame::Ping(_) | Frame::Pong(_)))) => continue,
                _ => return Ok(false),
            };
            match decode_event(&payload, scope) {
                Ok(event) if self.is_previous_done(&event) => continue,
                Err(error) if is_response_limit(&error) => return Err(error),
                _ => return Ok(false),
            }
        }
        Ok(false)
    }

    async fn next_event(&mut self, scope: Option<&ResponseScope>) -> http_client::Result<Value> {
        loop {
            let event = next_event(&mut self.socket, scope).await?;
            if !self.is_previous_done(&event) {
                return Ok(event);
            }
        }
    }
}

impl std::fmt::Debug for CodexTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CodexTransport")
    }
}

fn delta_body(body: &Value, cached: &Cached) -> Value {
    let (Some(request), Some(previous), Some(id), Some(replay_items)) = (
        body.as_object(),
        cached.body.as_object(),
        cached.response_id.as_ref(),
        cached.replay_items.as_ref(),
    ) else {
        return body.clone();
    };
    let is_option =
        |(key, _): &(&String, &Value)| !matches!(key.as_str(), "input" | "previous_response_id");
    let options = request.iter().filter(is_option);
    if options.clone().ne(previous.iter().filter(is_option)) {
        return body.clone();
    }
    let (Some(input), Some(old_input)) =
        (body["input"].as_array(), cached.body["input"].as_array())
    else {
        return body.clone();
    };
    let baseline_length = old_input.len() + replay_items.len();
    let Some((prefix, suffix)) = input.split_at_checked(baseline_length) else {
        return body.clone();
    };
    if prefix.iter().ne(old_input.iter().chain(replay_items))
        || suffix.iter().any(|item| {
            item["role"] == "assistant"
                || matches!(
                    item["type"].as_str(),
                    Some("reasoning" | "function_call" | "custom_tool_call")
                )
        })
    {
        return body.clone();
    }
    let mut delta: serde_json::Map<String, Value> = options
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    delta.insert("previous_response_id".into(), Value::String(id.clone()));
    delta.insert("input".into(), Value::Array(suffix.to_vec()));
    Value::Object(delta)
}

impl CodexTransport {
    pub(super) async fn stream(
        &self,
        transport: &ProviderTransport,
        mut request: Request<Bytes>,
        scope: Option<ResponseScope>,
    ) -> http_client::Result<http_client::StreamingResponse> {
        if let Some(scope) = &scope {
            scope.charge(0)?;
        }
        if let Some(response) = self.open(&request, scope.clone()).await? {
            return Ok(response);
        }
        if !request
            .headers()
            .contains_key(http::header::CONTENT_ENCODING)
            && let Ok(compressed) = zstd::bulk::compress(request.body(), SSE_COMPRESSION_LEVEL)
            && compressed.len() < request.body().len()
        {
            *request.body_mut() = Bytes::from(compressed);
            let headers = request.headers_mut();
            headers.remove(http::header::CONTENT_LENGTH);
            headers.insert(
                http::header::CONTENT_ENCODING,
                http::HeaderValue::from_static("zstd"),
            );
        }
        let response = transport.http_stream(request, scope).await?;
        Ok(if response.status().is_success() {
            normalize_codex_sse(response)
        } else {
            response
        })
    }

    async fn open(
        &self,
        request: &Request<Bytes>,
        scope: Option<ResponseScope>,
    ) -> http_client::Result<Option<http_client::StreamingResponse>> {
        if self.0.fallback.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match self.start(request, scope).await {
            Ok(response) => Ok(Some(response)),
            Err(error) if prevents_fallback(&error) => Err(error),
            Err(error) => {
                self.record_failure(request, SocketFailurePhase::BeforeStream, &error);
                Ok(None)
            }
        }
    }

    fn record_failure(
        &self,
        request: &Request<Bytes>,
        phase: SocketFailurePhase,
        error: &http_client::Error,
    ) {
        if !matches!(phase, SocketFailurePhase::Writing) {
            self.0.fallback.store(true, Ordering::Relaxed);
        }
        let (phase, fallback) = match phase {
            SocketFailurePhase::BeforeStream => ("before_stream_start", Some("sse")),
            SocketFailurePhase::Writing => ("writing_request", None),
            SocketFailurePhase::Streaming => ("after_stream_start", None),
            SocketFailurePhase::Continuation => ("continuation_recovery", None),
        };
        error::record_codex_socket_failure(error, phase, fallback, request.body().len());
    }

    async fn acquire(
        &self,
        request: &Request<Bytes>,
        mut recovery: Recovery,
        scope: Option<&ResponseScope>,
    ) -> http_client::Result<SocketTurn> {
        let body: Value =
            serde_json::from_slice(request.body()).map_err(http_client::Error::permanent)?;
        let uri = request
            .uri()
            .to_string()
            .replacen("https:", "wss:", 1)
            .replacen("http:", "ws:", 1);
        let mut headers = request.headers().clone();
        headers.remove("accept");
        headers.remove("content-type");
        headers.remove("content-length");
        headers.insert(
            "openai-beta",
            http::HeaderValue::from_static(CODEX_WEBSOCKET_BETA),
        );
        let request_id = body["prompt_cache_key"]
            .as_str()
            .unwrap_or(&self.0.request_id);
        let request_id =
            http::HeaderValue::from_str(request_id).map_err(http_client::Error::permanent)?;
        headers.insert("session-id", request_id.clone());
        headers.insert("x-client-request-id", request_id);
        loop {
            let (lease, mut cached) = self.connect_socket(&uri, &headers, scope).await?;
            let mut sent = delta_body(&body, &cached);
            sent["type"] = Value::String("response.create".into());
            let write = tokio::time::timeout(
                WRITE_TIMEOUT,
                cached.socket.send(Frame::Text(sent.to_string())),
            )
            .await
            .unwrap_or_else(|_| {
                Err(http_client::Error::transient(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "WebSocket write timed out",
                )))
            });
            if let Err(source) = write {
                // Rig cannot tell whether some of the frame reached the peer.
                return Err(self.stream_failure(request, SocketFailurePhase::Writing, source));
            }
            // Read before returning the stream: only pre-output transport failures may fall back.
            let first = cached.next_event(scope).await?;
            let code = rejection_code(&first);
            if code.is_some_and(|code| recovery.admit(code)) {
                continue;
            }
            if code == Some(CONNECTION_LIMIT) {
                return Err(http_client::Error::transient(ConnectionLimitReached));
            }
            cached.body = body;
            return Ok(SocketTurn {
                cached: Some(cached),
                first: Some(first),
                lease: Some(lease),
                request: request.clone(),
                recovery,
                may_replay: true,
            });
        }
    }

    async fn connect_socket(
        &self,
        uri: &str,
        headers: &http::HeaderMap,
        scope: Option<&ResponseScope>,
    ) -> http_client::Result<(SocketLease, Cached)> {
        let lease = SocketLease {
            state: self.0.clone(),
            primary: !self.0.busy.swap(true, Ordering::Acquire),
        };
        let cached = if lease.primary {
            self.0.cached.lock().unwrap().take()
        } else {
            None
        };
        if let Some(mut entry) = cached
            && entry.uri == uri
            && entry.headers == *headers
            && entry.idle.elapsed() < IDLE_TTL
            && entry.created.elapsed() < MAX_AGE
            && entry.check_idle(scope)?
        {
            return Ok((lease, entry));
        }
        let mut upgrade = Request::builder()
            .uri(uri)
            .body(NoBody)
            .map_err(http_client::Error::Protocol)?;
        *upgrade.headers_mut() = headers.clone();
        let socket = rig_tungstenite::TungsteniteClient::new()
            .connect(
                upgrade,
                ConnectOptions::new().with_timeout(Some(CONNECT_TIMEOUT)),
            )
            .await?;
        let now = Instant::now();
        Ok((
            lease,
            Cached {
                socket,
                created: now,
                idle: now,
                headers: headers.clone(),
                uri: uri.into(),
                body: Value::Null,
                response_id: None,
                replay_items: None,
            },
        ))
    }

    async fn start(
        &self,
        request: &Request<Bytes>,
        scope: Option<ResponseScope>,
    ) -> http_client::Result<http_client::StreamingResponse> {
        let turn = self
            .acquire(request, Recovery::default(), scope.as_ref())
            .await?;
        let owner = self.clone();
        let stream = futures::stream::try_unfold(
            (turn, owner, scope),
            |(mut turn, owner, scope)| async move {
                loop {
                    let Some(mut cached) = turn.cached.take() else {
                        return Ok(None);
                    };
                    let mut event = match turn.first.take() {
                        Some(event) => event,
                        None => cached.next_event(scope.as_ref()).await.map_err(|error| {
                            owner.stream_failure(
                                &turn.request,
                                SocketFailurePhase::Streaming,
                                error,
                            )
                        })?,
                    };
                    if turn.may_replay
                        && rejection_code(&event) == Some(MISSING_CONTINUATION)
                        && turn.recovery.admit(MISSING_CONTINUATION)
                    {
                        drop(cached);
                        turn.lease.take();
                        turn = owner
                            .acquire(&turn.request, turn.recovery, scope.as_ref())
                            .await
                            .map_err(|error| {
                                owner.stream_failure(
                                    &turn.request,
                                    SocketFailurePhase::Continuation,
                                    error,
                                )
                            })?;
                        continue;
                    }
                    // Only lifecycle events leave the decoder's output untouched.
                    turn.may_replay &= matches!(
                        event["type"].as_str(),
                        Some(
                            "response.created"
                                | "response.queued"
                                | "response.in_progress"
                                | "keepalive"
                        )
                    );
                    let terminal = normalize_terminal(&mut event);
                    let payload = event.to_string();
                    let rejection = rejection_kind(&event);
                    if let Some(kind) = rejection.filter(|_| is_codex_origin(turn.request.uri())) {
                        return Err(http_client::Error::permanent(CodexRejection(
                            rig::error::ProviderError::from_provider_body(payload),
                            kind,
                        )));
                    }
                    let bytes = Bytes::from(format!("data: {payload}\n\n"));
                    if let Some(terminal) = terminal {
                        let lease = turn.lease.take().unwrap();
                        lease.finish(cached, &event["response"], terminal).await;
                    } else if rejection.is_some() {
                        drop(cached);
                        turn.lease.take();
                    } else {
                        turn.cached = Some(cached);
                    }
                    return Ok(Some((bytes, (turn, owner, scope))));
                }
            },
        );
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Box::pin(stream) as http_client::BoxedStream)
            .map_err(http_client::Error::Protocol)
    }

    fn stream_failure(
        &self,
        request: &Request<Bytes>,
        phase: SocketFailurePhase,
        source: http_client::Error,
    ) -> http_client::Error {
        if prevents_fallback(&source) {
            return source;
        }
        self.record_failure(request, phase, &source);
        http_client::Error::transient(CodexTransportError { phase, source })
    }
}

struct SocketTurn {
    cached: Option<Cached>,
    first: Option<Value>,
    lease: Option<SocketLease>,
    request: Request<Bytes>,
    recovery: Recovery,
    may_replay: bool,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::provider) enum RejectionKind {
    Error,
    ResponseFailed,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct CodexRejection(#[source] rig::error::ProviderError, RejectionKind);

pub(in crate::provider) fn codex_rejection(
    error: &rig::error::ProviderError,
) -> Option<(&rig::error::ProviderError, RejectionKind)> {
    let rig::error::ProviderError::Http(error) = error else {
        return None;
    };
    let http_client::Error::Permanent(source) = error.as_ref() else {
        return None;
    };
    source
        .downcast_ref::<CodexRejection>()
        .map(|error| (&error.0, error.1))
}

fn is_codex_origin(uri: &http::Uri) -> bool {
    uri.scheme_str() == Some("https")
        && uri
            .host()
            .is_some_and(|host| host.eq_ignore_ascii_case("chatgpt.com"))
        && uri.port_u16().is_none_or(|port| port == 443)
        && uri.path() == "/backend-api/codex/responses"
}

const MISSING_CONTINUATION: &str = "previous_response_not_found";
const CONNECTION_LIMIT: &str = "websocket_connection_limit_reached";

fn rejection_kind(event: &Value) -> Option<RejectionKind> {
    match event["type"].as_str()? {
        "error" => Some(RejectionKind::Error),
        "response.failed" => Some(RejectionKind::ResponseFailed),
        _ => None,
    }
}

fn rejection_code(event: &Value) -> Option<&str> {
    match rejection_kind(event)? {
        RejectionKind::Error => event["code"]
            .as_str()
            .or_else(|| event["error"]["code"].as_str()),
        RejectionKind::ResponseFailed => event["response"]["error"]["code"].as_str(),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{CONNECTION_LIMIT}")]
struct ConnectionLimitReached;

#[derive(Default)]
struct Recovery {
    missing_continuation: bool,
    connection_limit: bool,
}

impl Recovery {
    fn admit(&mut self, code: &str) -> bool {
        let used = match code {
            MISSING_CONTINUATION => &mut self.missing_continuation,
            CONNECTION_LIMIT => &mut self.connection_limit,
            _ => return false,
        };
        !std::mem::replace(used, true)
    }
}

#[derive(Clone, Copy, Debug)]
enum SocketFailurePhase {
    BeforeStream,
    Writing,
    Streaming,
    Continuation,
}

impl SocketFailurePhase {
    fn description(&self) -> &'static str {
        match self {
            Self::BeforeStream => "Codex WebSocket failed before streaming",
            Self::Writing => "Codex WebSocket request write failed",
            Self::Streaming => "Codex WebSocket stream failed",
            Self::Continuation => "Codex WebSocket continuation recovery failed",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{}: {source}", phase.description())]
struct CodexTransportError {
    phase: SocketFailurePhase,
    #[source]
    source: http_client::Error,
}

pub(in crate::provider) fn websocket_failure(
    error: &http_client::Error,
) -> Option<(&'static str, &http_client::Error)> {
    let http_client::Error::Transient(source) = error else {
        return None;
    };
    source
        .downcast_ref::<CodexTransportError>()
        .map(|error| (error.phase.description(), &error.source))
}

#[derive(Debug, thiserror::Error)]
#[error("Invalid Codex WebSocket JSON: {0}")]
struct CodexProtocolError(String);

pub(in crate::provider) fn is_protocol_error(error: &http_client::Error) -> bool {
    matches!(error, http_client::Error::Permanent(source) if source.is::<CodexProtocolError>())
}

#[derive(Debug)]
struct SocketClosed(Option<rig::ws_client::CloseFrame>);

impl std::error::Error for SocketClosed {}

impl std::fmt::Display for SocketClosed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WebSocket closed")?;
        if let Some(frame) = &self.0 {
            write!(formatter, " {}", frame.code)?;
            let reason = frame.reason.trim();
            if !reason.is_empty() {
                write!(formatter, " {reason}")?;
            } else if frame.code == MESSAGE_TOO_BIG {
                formatter.write_str(" message too big")?;
            }
        }
        Ok(())
    }
}

fn is_response_limit(error: &http_client::Error) -> bool {
    matches!(error, http_client::Error::Permanent(source) if source.is::<ResponseLimit>())
}

fn prevents_fallback(error: &http_client::Error) -> bool {
    is_protocol_error(error)
        || is_response_limit(error)
        || matches!(error, http_client::Error::Transient(source) if source.downcast_ref::<CodexTransportError>()
            .is_some_and(|error| matches!(error.phase, SocketFailurePhase::Writing)))
}

async fn next_event(
    socket: &mut BoxedWebSocketConnection,
    scope: Option<&ResponseScope>,
) -> http_client::Result<Value> {
    let payload = tokio::time::timeout(RESPONSE_IDLE_TIMEOUT, async {
        loop {
            match socket.recv().await? {
                Some(Frame::Text(text)) => return Ok(Bytes::from(text)),
                Some(Frame::Binary(bytes)) => return Ok(bytes),
                Some(Frame::Ping(bytes)) => socket.send(Frame::Pong(bytes)).await?,
                Some(Frame::Pong(_)) => {}
                Some(Frame::Close(frame)) => {
                    return Err(http_client::Error::transient(SocketClosed(frame)));
                }
                None => return Err(http_client::Error::transient(SocketClosed(None))),
            }
        }
    })
    .await
    .map_err(|_| {
        http_client::Error::transient(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "WebSocket idle timeout",
        ))
    })??;
    decode_event(&payload, scope)
}

fn decode_event(payload: &[u8], scope: Option<&ResponseScope>) -> http_client::Result<Value> {
    if let Some(scope) = scope {
        scope.charge(payload.len())?;
    }
    serde_json::from_slice(payload)
        .map_err(|error| http_client::Error::permanent(CodexProtocolError(error.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use rig::http_client::HttpClientExt;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::pin::Pin;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    type SocketFuture<'a, T> = Pin<Box<dyn Future<Output = http_client::Result<T>> + Send + 'a>>;

    struct Socket {
        events: VecDeque<Frame>,
        sent: Arc<Mutex<Vec<Value>>>,
        stall_after_events: bool,
        stall_write: bool,
    }

    impl rig::ws_client::WebSocketConnection for Socket {
        fn send(&mut self, frame: Frame) -> SocketFuture<'_, ()> {
            if self.stall_write {
                return Box::pin(std::future::pending());
            }
            if let Frame::Text(text) = frame {
                self.sent
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str(&text).unwrap());
            }
            Box::pin(async { Ok(()) })
        }
        fn recv(&mut self) -> SocketFuture<'_, Option<Frame>> {
            Box::pin(async move {
                tokio::task::yield_now().await;
                let event = self.events.pop_front();
                if event.is_none() && self.stall_after_events {
                    return std::future::pending().await;
                }
                Ok(event)
            })
        }
        fn close(&mut self, _: Option<rig::ws_client::CloseFrame>) -> SocketFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    fn fixture(events: Vec<Value>) -> (CodexTransport, Arc<Mutex<Vec<Value>>>) {
        let owner = CodexTransport::default();
        let sent = Arc::new(Mutex::new(Vec::new()));
        *owner.0.cached.lock().unwrap() = Some(Cached {
            socket: Box::new(Socket {
                events: events
                    .into_iter()
                    .map(|event| Frame::Text(event.to_string()))
                    .collect(),
                sent: sent.clone(),
                stall_after_events: false,
                stall_write: false,
            }),
            created: Instant::now(),
            idle: Instant::now(),
            headers: {
                let mut headers = http::HeaderMap::new();
                let request_id = http::HeaderValue::from_str(&owner.0.request_id).unwrap();
                headers.insert(
                    "openai-beta",
                    http::HeaderValue::from_static(CODEX_WEBSOCKET_BETA),
                );
                headers.insert("session-id", request_id.clone());
                headers.insert("x-client-request-id", request_id);
                headers
            },
            uri: "ws://localhost/responses".into(),
            body: json!({"model":"test", "input":["user"]}),
            response_id: Some("previous".into()),
            replay_items: Some(vec![json!("assistant")]),
        });
        (owner, sent)
    }

    fn request(input: Value) -> Request<Bytes> {
        Request::builder()
            .uri("http://localhost/responses")
            .body(Bytes::from(
                json!({"model":"test", "input":input}).to_string(),
            ))
            .unwrap()
    }

    async fn receive_http_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut stream = BufReader::new(stream);
        let mut headers = String::new();
        loop {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
            if headers.ends_with("\r\n\r\n") {
                break;
            }
        }
        headers.make_ascii_lowercase();
        let length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |length| length.parse().unwrap());
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        (headers, body)
    }

    #[tokio::test]
    async fn codex_sse_compresses_full_json() {
        for (codex, bounded) in [(true, false), (true, true), (false, false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                if codex {
                    let (upgrade, _) = receive_http_request(&mut stream).await;
                    assert!(upgrade.contains("upgrade: websocket\r\n"));
                    stream.write_all(b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                    (stream, _) = listener.accept().await.unwrap();
                }
                let request = receive_http_request(&mut stream).await;
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n16\r\ndata: {\"type\":\"respons\r\n").await.unwrap();
                stream
                    .write_all(b"A\r\ne.done\"}\n\n\r\n0\r\n\r\n")
                    .await
                    .unwrap();
                request
            });
            let body =
                Bytes::from(json!({"input":["context ".repeat(256), "followup"]}).to_string());
            let request = Request::post(format!("http://{address}/backend-api/codex/responses"))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::CONTENT_LENGTH, body.len())
                .body(body.clone())
                .unwrap();
            let transport = if codex {
                ProviderTransport::codex()
            } else {
                ProviderTransport::default()
            };
            let (headers, mut received) = tokio::time::timeout(Duration::from_secs(5), async {
                let send = async { transport.send_streaming(request).await };
                let response = if bounded {
                    ResponseScope::new(1024).run(send).await
                } else {
                    send.await
                };
                let response = response.unwrap();
                assert_eq!(response.status(), http::StatusCode::OK);
                let chunks = response.into_body().collect::<Vec<_>>().await;
                let chunks: Vec<_> = chunks
                    .into_iter()
                    .flat_map(|chunk| chunk.unwrap())
                    .collect();
                let expected = if codex {
                    "response.completed"
                } else {
                    "response.done"
                };
                assert_eq!(
                    chunks,
                    format!("data: {{\"type\":\"{expected}\"}}\n\n").as_bytes()
                );
                server.await.unwrap()
            })
            .await
            .unwrap();
            if codex {
                assert!(headers.contains("content-encoding: zstd\r\n"));
                assert!(received.len() < body.len());
                received = zstd::bulk::decompress(&received, body.len()).unwrap();
            } else {
                assert!(!headers.contains("content-encoding:"));
            }
            assert_eq!(received, body);
        }
    }

    #[tokio::test]
    async fn codex_sse_http_retry_is_opt_in() {
        use http::StatusCode;

        for (retries, status, delay_ms, code, expected_requests) in [
            (
                0,
                StatusCode::TOO_MANY_REQUESTS,
                0,
                "rate_limit_exceeded",
                1,
            ),
            (
                1,
                StatusCode::TOO_MANY_REQUESTS,
                0,
                "rate_limit_exceeded",
                2,
            ),
            (
                1,
                StatusCode::TOO_MANY_REQUESTS,
                61_000,
                "rate_limit_exceeded",
                1,
            ),
            (
                1,
                StatusCode::TOO_MANY_REQUESTS,
                0,
                "usage_limit_reached",
                1,
            ),
            (1, StatusCode::BAD_REQUEST, 0, "rate_limit_exceeded", 1),
        ] {
            let transport = ProviderTransport::codex().with_http_retries(retries);
            transport
                .codex
                .as_ref()
                .unwrap()
                .0
                .fallback
                .store(true, Ordering::Relaxed);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (requests, mut observed) = tokio::sync::mpsc::unbounded_channel();
            let server = tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    requests
                        .send(receive_http_request(&mut stream).await.1)
                        .unwrap();
                    let body = json!({"error": {"code": code}}).to_string();
                    let response = format!(
                        "HTTP/1.1 {status}\r\nRetry-After-Ms: {delay_ms}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let request = Request::post(format!("http://{address}/backend-api/codex/responses"))
                .body(Bytes::from_static(b"{}"))
                .unwrap();
            let result =
                tokio::time::timeout(Duration::from_secs(5), transport.send_streaming(request))
                    .await
                    .unwrap();
            assert!(
                matches!(result, Err(error) if error.non_success_status() == Some(status)
                && error.non_success_body().is_some_and(|body| body.contains(code)))
            );
            let bodies = std::iter::from_fn(|| observed.try_recv().ok()).collect::<Vec<_>>();
            assert_eq!(bodies, vec![b"{}".to_vec(); expected_requests]);
            server.abort();
        }
    }

    #[tokio::test]
    async fn codex_sse_deadlines_are_retryable() {
        for stalled_body in [false, true] {
            const CHUNK: &str = "data: {}\n\n";
            let transport = ProviderTransport::codex();
            transport
                .codex
                .as_ref()
                .unwrap()
                .0
                .fallback
                .store(true, Ordering::Relaxed);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (ready, received) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (headers, body) = receive_http_request(&mut stream).await;
                assert!(!headers.contains("content-encoding:"));
                assert_eq!(body, b"{}");
                let _ = ready.send(());
                if stalled_body {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{CHUNK}",
                        CHUNK.len() * 2
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
                std::future::pending::<()>().await;
            });
            let request = Request::post(format!("http://{address}/backend-api/codex/responses"))
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Bytes::from_static(b"{}"))
                .unwrap();
            let send = async {
                let send = async { transport.send_streaming(request).await };
                if stalled_body {
                    ResponseScope::new(1024).run(send).await
                } else {
                    send.await
                }
            };
            tokio::pin!(send);
            let guard = RESPONSE_IDLE_TIMEOUT + Duration::from_secs(1);
            let error = if stalled_body {
                let mut body = tokio::time::timeout(Duration::from_secs(5), async {
                    let mut body = send.await.unwrap().into_body();
                    assert_eq!(body.next().await.unwrap().unwrap(), CHUNK);
                    body
                })
                .await
                .unwrap();
                tokio::time::pause();
                tokio::time::timeout(guard, body.next())
                    .await
                    .expect("SSE body should time out")
                    .unwrap()
                    .unwrap_err()
            } else {
                tokio::select! {
                    received = tokio::time::timeout(Duration::from_secs(5), received) => received.unwrap().unwrap(),
                    _ = &mut send => panic!("SSE completed before the server sent headers"),
                }
                tokio::time::pause();
                match tokio::time::timeout(guard, send)
                    .await
                    .expect("SSE headers should time out")
                {
                    Err(error) => error,
                    Ok(_) => panic!("expected a header timeout"),
                }
            };
            tokio::time::resume();
            server.abort();
            assert!(matches!(&error, http_client::Error::Transient(source)
                if source.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout)));
            let facts = error::error_facts(&error.into());
            assert!(facts.retryable);
        }
    }

    #[tokio::test]
    async fn raw_frame_budget_precedes_parse_and_recovery() {
        for payload in [
            format!("{}{{", " ".repeat(1024)),
            format!(
                "{}{{\"type\":\"error\",\"code\":\"{MISSING_CONTINUATION}\"}}",
                " ".repeat(1024)
            ),
            format!("{}{{\"type\":\"response.completed\"}}", " ".repeat(1024)),
        ] {
            let (owner, sent) = fixture(vec![]);
            owner.0.cached.lock().unwrap().as_mut().unwrap().socket = Box::new(Socket {
                events: VecDeque::from([Frame::Text(payload)]),
                sent: sent.clone(),
                stall_after_events: false,
                stall_write: false,
            });
            let scope = ResponseScope::new(128);
            let result = owner.open(&request(json!([])), Some(scope.clone())).await;
            assert!(
                matches!(result, Err(http_client::Error::Permanent(source)) if source.is::<ResponseLimit>())
            );
            assert_eq!(scope.exceeded_status(), Some(None));
            assert_eq!(sent.lock().unwrap().len(), 1);
            assert!(!owner.0.fallback.load(Ordering::Relaxed));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn write_deadline_does_not_replay() {
        let (owner, sent) = fixture(vec![]);
        owner.0.cached.lock().unwrap().as_mut().unwrap().socket = Box::new(Socket {
            events: VecDeque::new(),
            sent,
            stall_after_events: false,
            stall_write: true,
        });
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            owner.open(&request(json!([])), None),
        )
        .await
        .expect("write must have its own deadline");
        assert!(matches!(result, Err(error) if error.to_string().contains("write timed out")));
        assert!(started.elapsed() < Duration::from_secs(60));
        assert!(owner.0.cached.lock().unwrap().is_none());
        assert!(!owner.0.fallback.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn replaces_closed_idle_socket_before_sending() {
        use futures::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}/responses", listener.local_addr().unwrap());
        let owner = CodexTransport::default();
        let mut request = request(json!(["user", "assistant", "followup"]));
        *request.uri_mut() = uri.parse().unwrap();
        let (closed, ready) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut closed = Some(closed);
            for id in ["first", "second"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let sent = socket.next().await.unwrap().unwrap();
                let body: Value = serde_json::from_str(sent.to_text().unwrap()).unwrap();
                assert_eq!(body["input"], json!(["user", "assistant", "followup"]));
                assert!(body.get("previous_response_id").is_none());
                socket
                    .send(Message::Text(
                        json!({"type":"response.completed", "response":{"id":id}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                if let Some(closed) = closed.take() {
                    socket.close(None).await.unwrap();
                    closed.send(()).unwrap();
                }
            }
        });
        let mut response = owner
            .open(&request, None)
            .await
            .unwrap()
            .unwrap()
            .into_body();
        assert!(response.next().await.unwrap().is_ok());
        assert!(response.next().await.is_none());
        ready.await.unwrap();
        let mut response = tokio::time::timeout(Duration::from_secs(5), owner.open(&request, None))
            .await
            .unwrap()
            .unwrap()
            .expect("idle close must not fall back to SSE")
            .into_body();
        let bytes = response.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("second"));
        assert!(!owner.0.fallback.load(Ordering::Relaxed));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ignores_previous_terminal_on_reuse() {
        let (owner, _) = fixture(vec![
            json!({"type":"response.completed", "response":{"id":"first"}}),
            json!({"type":"response.created", "response":{"id":"second"}}),
            json!({"type":"response.done", "response":{"id":"first"}}),
            json!({"type":"response.done", "response":{"id":"second"}}),
        ]);
        for id in ["first", "second"] {
            let mut stream = owner
                .open(&request(json!([])), None)
                .await
                .unwrap()
                .unwrap()
                .into_body();
            if id == "second" {
                let created = stream.next().await.unwrap().unwrap();
                assert!(String::from_utf8_lossy(&created).contains("response.created"));
            }
            let chunk = stream.next().await.unwrap().unwrap();
            let text = String::from_utf8_lossy(&chunk);
            assert!(
                text.contains("response.completed") && text.contains(id),
                "{text}"
            );
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn terminal_without_id_ends_turn_without_continuation() {
        let (owner, sent) = fixture(vec![
            json!({"type":"response.done", "response":{"status":"completed"}}),
            json!({"type":"response.completed", "response":{"id":"next"}}),
        ]);
        for input in [
            json!(["user", "assistant", "followup"]),
            json!(["next prompt"]),
        ] {
            let mut stream = owner
                .open(&request(input), None)
                .await
                .unwrap()
                .unwrap()
                .into_body();
            let chunk = stream.next().await.unwrap().unwrap();
            assert!(String::from_utf8_lossy(&chunk).contains("response.completed"));
            assert!(stream.next().await.is_none());
        }
        let sent = sent.lock().unwrap();
        assert_eq!(sent[0]["previous_response_id"], "previous");
        assert!(sent[1].get("previous_response_id").is_none());
        assert_eq!(sent[1]["input"], json!(["next prompt"]));
        assert!(!owner.0.fallback.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn codex_tool_cycle_sends_delta() {
        use crate::context::{HistoryTarget, convert_history_for_target};
        use crate::provider::{ProviderApi, ProviderHistoryPolicy, generation};
        use crate::transcript::Transcript;
        use futures::SinkExt;
        use rig::completion::ToolDefinition;
        use rig::providers::{chatgpt, openai::wire::OpenAIConfig};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                    assert_eq!(
                        request.headers()["openai-beta"],
                        "responses_websockets=2026-02-06"
                    );
                    assert_eq!(
                        request.headers()["session-id"],
                        request.headers()["x-client-request-id"]
                    );
                    Ok(response)
                },
            )
            .await
            .unwrap();
            let mut requests = Vec::new();
            for response in [
                json!({"id":"resp_tools", "status":"completed", "output":[
                    {"type":"reasoning", "id":"rs_1", "summary":[], "encrypted_content":"ciphertext"},
                    {"type":"function_call", "id":"fc_1", "call_id":"call_1", "name":"lookup", "arguments":"{ \"key\": 1 }", "status":"completed"}
                ]}),
                json!({"id":"resp_done", "status":"completed", "output":[
                    {"type":"message", "id":"msg_1", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done", "annotations":[]}]}
                ]}),
                json!({"id":"resp_branch", "status":"completed", "output":[
                    {"type":"message", "id":"msg_2", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"separate", "annotations":[]}]}
                ]}),
            ] {
                let request = socket.next().await.unwrap().unwrap();
                requests.push(serde_json::from_str::<Value>(request.to_text().unwrap()).unwrap());
                socket
                    .send(Message::Text(
                        json!({"type":"response.completed", "response":response})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            requests
        });
        let target = HistoryTarget {
            api: Some(ProviderApi::OpenAiCodexResponses),
            provider: "openai-codex".into(),
            model: "gpt-5.3-codex".into(),
        };
        let model = OpenAIConfig::with_key(&chatgpt::DIALECT, "test-key")
            .with_base_url(format!("http://{address}/backend-api/codex"))
            .connect(ProviderTransport::codex())
            .responses(&target.model)
            .erase();
        let request = |transcript: &Transcript| {
            generation::request_builder(
                convert_history_for_target(transcript, Some(&target)).unwrap(),
                ProviderHistoryPolicy::Native,
            )
            .unwrap()
            .tool(ToolDefinition::new(
                rig::message::ToolName::new("lookup").unwrap(),
                "Lookup a key",
                json!({"type":"object", "properties":{"key":{"type":"integer"}}, "required":["key"]}),
            ))
        };

        let requests = tokio::time::timeout(Duration::from_secs(5), async {
            let mut transcript = Transcript::new();
            transcript.append_user_message("lookup a key");
            let response = model
                .stream(request(&transcript))
                .unwrap()
                .finish()
                .await
                .unwrap();
            let content = response
                .choice
                .iter()
                .map(|block| generation::content_block(block).unwrap())
                .collect();
            let tool_id = generation::tool_item_id(response.tool_calls().next().unwrap());
            transcript.append_assistant_message(
                generation::response_execution(&response, target.api),
                None,
                content,
                target.provider.as_str().into(),
                target.api.unwrap(),
                target.model.as_str().into(),
                Default::default(),
                "tool_use".into(),
            );
            transcript.append_tool_result(&tool_id, "found", false, None);
            let response = model
                .stream(request(&transcript))
                .unwrap()
                .finish()
                .await
                .unwrap();
            assert_eq!(response.text(), "done");

            let mut branch = Transcript::new();
            branch.append_user_message("new branch");
            let response = model
                .stream(request(&branch))
                .unwrap()
                .finish()
                .await
                .unwrap();
            assert_eq!(response.text(), "separate");
            server.await.unwrap()
        })
        .await
        .unwrap();
        assert!(requests[0].get("previous_response_id").is_none());
        assert_eq!(
            requests[1]["previous_response_id"], "resp_tools",
            "{}",
            requests[1]
        );
        assert_eq!(
            requests[1]["input"],
            json!([{"type":"function_call_output", "call_id":"call_1", "output":"found", "status":"completed"}])
        );
        assert!(requests[2].get("previous_response_id").is_none());
        assert_eq!(requests[2]["input"][0]["content"][0]["text"], "new branch");
    }

    #[tokio::test]
    async fn reconnects_use_fresh_full_context_and_distinct_exhaustion_policies() {
        use futures::SinkExt;
        let missing = MISSING_CONTINUATION;
        let limit = CONNECTION_LIMIT;
        const COMPLETED: &str = "response.completed";
        for (prelude, first, following, expected, missing_budget) in [
            (None, missing, vec![Some(limit), None], Some(COMPLETED), 0),
            (None, limit, vec![Some(missing), None], Some(COMPLETED), 0),
            (None, limit, vec![Some(limit)], None, 0),
            (None, missing, vec![Some(missing)], Some(missing), 0),
            (None, missing, vec![None], Some(COMPLETED), 1),
            (
                Some("response.created"),
                missing,
                vec![None],
                Some(COMPLETED),
                0,
            ),
            (
                Some("response.created"),
                missing,
                vec![None],
                Some(COMPLETED),
                1,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let uri = format!("http://{}/responses", listener.local_addr().unwrap());
            let mut events = Vec::new();
            if let Some(event_type) = prelude {
                events.push(json!({"type":event_type, "response":{"id":"rejected"}}));
            }
            let rejection = |code| json!({"type":"error", "error":{"code":code, "message":code}});
            let terminal =
                json!({"type":"response.completed", "response":{"id":"next", "output":[]}});
            events.push(rejection(first));
            let total = events
                .iter()
                .map(|event| event.to_string().len())
                .sum::<usize>()
                + following
                    .iter()
                    .map(|code| match code {
                        Some(code) => rejection(code).to_string().len(),
                        None => terminal.to_string().len(),
                    })
                    .sum::<usize>();
            let scope = ResponseScope::new(total - missing_budget);
            let (owner, _) = fixture(events);
            owner.0.cached.lock().unwrap().as_mut().unwrap().uri = uri.replacen("http:", "ws:", 1);
            let mut request = request(json!(["user", "assistant", "followup"]));
            *request.uri_mut() = uri.parse().unwrap();
            let server = tokio::spawn(async move {
                for code in following {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let sent = socket.next().await.unwrap().unwrap();
                    let body: Value = serde_json::from_str(sent.to_text().unwrap()).unwrap();
                    assert!(body.get("previous_response_id").is_none());
                    assert_eq!(body["input"], json!(["user", "assistant", "followup"]));
                    let payload = code
                        .map_or_else(|| terminal.to_string(), |code| rejection(code).to_string());
                    socket
                        .send(tokio_tungstenite::tungstenite::Message::Text(
                            payload.into(),
                        ))
                        .await
                        .unwrap();
                }
            });
            let response = tokio::time::timeout(
                Duration::from_secs(5),
                owner.open(&request, Some(scope.clone())),
            )
            .await
            .unwrap();
            if missing_budget != 0 {
                let error = match response {
                    Err(error) => error,
                    Ok(Some(response)) => {
                        let mut stream = response.into_body();
                        assert!(stream.next().await.unwrap().is_ok());
                        stream.next().await.unwrap().unwrap_err()
                    }
                    Ok(None) => panic!("response budget must not trigger SSE fallback"),
                };
                assert!(is_response_limit(&error));
                assert_eq!(scope.exceeded_status(), Some(None));
            } else if let Some(expected) = expected {
                let response = response.unwrap();
                let stream = response.expect("unexpected SSE fallback").into_body();
                let chunks =
                    tokio::time::timeout(Duration::from_secs(5), stream.collect::<Vec<_>>())
                        .await
                        .unwrap();
                let events: Vec<_> = chunks
                    .iter()
                    .map(|chunk| String::from_utf8_lossy(chunk.as_ref().unwrap()))
                    .collect();
                assert_eq!(events.len(), 1 + usize::from(prelude.is_some()));
                if let Some(prelude) = prelude {
                    assert!(events[0].contains(prelude));
                }
                assert!(events.last().unwrap().contains(expected), "{events:?}");
            } else {
                assert!(response.unwrap().is_none());
            }
            assert_eq!(owner.0.fallback.load(Ordering::Relaxed), expected.is_none());
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn missing_continuation_after_output_is_not_replayed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}/responses", listener.local_addr().unwrap());
        let mut request = request(json!(["user", "assistant", "followup"]));
        *request.uri_mut() = uri.parse().unwrap();

        for output in [
            json!({"type":"response.output_text.delta", "delta":"partial"}),
            json!({"type":"response.reasoning_summary_text.delta", "delta":"partial"}),
            json!({"type":"response.output_item.added", "item":{"type":"function_call", "call_id":"call_1", "name":"test"}}),
        ] {
            let output_type = output["type"].as_str().unwrap().to_owned();
            let (owner, _) = fixture(vec![
                json!({"type":"response.created", "response":{"id":"next"}}),
                output,
                json!({"type":"error", "error":{"code":MISSING_CONTINUATION, "message":"missing continuation"}}),
            ]);
            owner.0.cached.lock().unwrap().as_mut().unwrap().uri = uri.replacen("http:", "ws:", 1);
            let mut stream = owner
                .open(&request, None)
                .await
                .unwrap()
                .unwrap()
                .into_body();
            assert!(stream.next().await.unwrap().is_ok());
            let chunk = stream.next().await.unwrap().unwrap();
            assert!(String::from_utf8_lossy(&chunk).contains(&output_type));

            let rejection = tokio::select! {
                biased;
                _ = listener.accept() => panic!("replayed after {output_type}"),
                chunk = stream.next() => chunk.unwrap().unwrap(),
                _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("missing rejection after {output_type}"),
            };
            assert!(String::from_utf8_lossy(&rejection).contains(MISSING_CONTINUATION));
            assert!(stream.next().await.is_none());
            assert!(!owner.0.fallback.load(Ordering::Relaxed));
        }
    }

    #[tokio::test]
    async fn invalid_json_is_not_a_transport_fallback() {
        let (owner, sent) = fixture(vec![]);
        owner.0.cached.lock().unwrap().as_mut().unwrap().socket = Box::new(Socket {
            events: VecDeque::from([Frame::Text("{".into())]),
            sent,
            stall_after_events: false,
            stall_write: false,
        });
        let result = owner.open(&request(json!([])), None).await;
        let error: rig::error::ProviderError = match result {
            Err(error) => error.into(),
            Ok(_) => panic!("invalid JSON must fail without SSE replay"),
        };
        let facts = error::error_facts(&error);
        assert_eq!(facts.kind, error::ProviderErrorKind::InvalidResponse);
        assert!(!facts.retryable);
        let message = error::failure_message(&error, &facts, "openai-codex", None);
        assert!(
            message.starts_with("Invalid Codex WebSocket JSON:"),
            "{message}"
        );
        assert!(!owner.0.fallback.load(Ordering::Relaxed));
        assert!(owner.0.cached.lock().unwrap().is_none());
        assert!(!owner.0.busy.load(Ordering::Acquire));
    }

    proptest::proptest! {
        #[test]
        fn delta_never_removes_unmatched_context(
            history in proptest::collection::vec(proptest::prelude::any::<i32>(), 0..20),
            output in proptest::collection::vec(proptest::prelude::any::<i32>(), 0..20),
            suffix in proptest::collection::vec(proptest::prelude::any::<i32>(), 0..20),
        ) {
            let (owner, _) = fixture(vec![]);
            let mut cached = owner.0.cached.lock().unwrap();
            let cached = cached.as_mut().unwrap();
            cached.body = json!({"model":"test", "input":history, "previous_response_id":"older"});
            cached.replay_items = Some(output.iter().map(|value| json!(value)).collect());
            let input: Vec<_> = history.iter().chain(&output).chain(&suffix).copied().collect();
            let mut body = json!({"model":"test", "input":input});
            proptest::prop_assert_eq!(delta_body(&body, cached), json!({"model":"test", "previous_response_id":"previous", "input":suffix}));
            if !history.is_empty() || !output.is_empty() {
                let mut branch = body.clone();
                branch["input"][0] = Value::Null;
                proptest::prop_assert_eq!(delta_body(&branch, cached), branch);
                branch = json!({"model":"test", "input":[]});
                proptest::prop_assert_eq!(delta_body(&branch, cached), branch);
            }
            body["model"] = json!("changed");
            proptest::prop_assert_eq!(delta_body(&body, cached), body);
        }
    }

    #[tokio::test]
    async fn busy_connection_uses_uncached_temporary_socket() {
        use futures::SinkExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}/responses", listener.local_addr().unwrap());
        let (owner, _) = fixture(vec![
            json!({"type":"response.completed", "response":{"id":"primary", "output":[]}}),
        ]);
        owner.0.cached.lock().unwrap().as_mut().unwrap().uri = uri.replacen("http:", "ws:", 1);
        let mut request = request(json!([]));
        *request.uri_mut() = uri.parse().unwrap();
        let primary = owner.open(&request, None).await.unwrap().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let sent = socket.next().await.unwrap().unwrap();
            let body: Value = serde_json::from_str(sent.to_text().unwrap()).unwrap();
            assert!(body.get("previous_response_id").is_none());
            socket.send(tokio_tungstenite::tungstenite::Message::Text(json!({"type":"response.completed", "response":{"id":"temporary", "output":[]}}).to_string().into())).await.unwrap();
        });
        let temporary = owner.open(&request, None).await.unwrap().unwrap();
        assert!(
            temporary
                .into_body()
                .collect::<Vec<_>>()
                .await
                .iter()
                .all(Result::is_ok)
        );
        assert!(owner.0.cached.lock().unwrap().is_none());
        assert!(
            primary
                .into_body()
                .collect::<Vec<_>>()
                .await
                .iter()
                .all(Result::is_ok)
        );
        assert_eq!(
            owner
                .0
                .cached
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .response_id
                .as_deref(),
            Some("primary")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dropping_stream_releases_primary_without_enabling_fallback() {
        let (owner, _) = fixture(vec![
            json!({"type":"response.created", "response":{"id":"pending"}}),
        ]);
        let response = owner
            .open(&request(json!([])), None)
            .await
            .unwrap()
            .unwrap();
        assert!(owner.0.busy.load(Ordering::Acquire));
        drop(response);
        assert!(!owner.0.busy.load(Ordering::Acquire));
        assert!(owner.0.cached.lock().unwrap().is_none());
        assert!(!owner.0.fallback.load(Ordering::Relaxed));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_before_output_enables_sticky_sse_fallback() {
        let (owner, sent) = fixture(vec![]);
        owner.0.cached.lock().unwrap().as_mut().unwrap().socket = Box::new(Socket {
            events: VecDeque::new(),
            sent,
            stall_after_events: true,
            stall_write: false,
        });
        let started = tokio::time::Instant::now();
        assert!(
            owner
                .open(&request(json!([])), None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(started.elapsed(), RESPONSE_IDLE_TIMEOUT);
        assert!(owner.0.fallback.load(Ordering::Relaxed));
        assert!(
            owner
                .open(&request(json!([])), None)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn socket_rejections_end_stream_and_confirm_only_native_origin() {
        let created = json!({"type":"response.created", "response":{"id":"next"}});
        for (prelude, event, reason) in [
            (
                None,
                json!({"type":"error", "error":{"code":"server_error", "message":"upstream unavailable"}}),
                "upstream unavailable",
            ),
            (
                None,
                json!({"type":"response.failed", "response":{"error":{
                    "code":"server_error", "message":"upstream unavailable"
                }}}),
                "upstream unavailable",
            ),
            (
                Some(&created),
                json!({"type":"response.failed", "response":{"error":{
                    "code":"invalid_prompt", "message":"invalid request"
                }}}),
                "invalid request",
            ),
        ] {
            for (uri, confirmed) in [
                ("https://chatgpt.com/backend-api/codex/responses", true),
                (
                    "https://chatgpt.com.example/backend-api/codex/responses",
                    false,
                ),
                ("http://chatgpt.com/backend-api/codex/responses", false),
                (
                    "https://chatgpt.com:8443/backend-api/codex/responses",
                    false,
                ),
                ("https://chatgpt.com/v1/responses", false),
            ] {
                let mut events = Vec::from_iter(prelude.cloned());
                events.extend([
                    event.clone(),
                    json!({"type":"response.completed", "response":{"id":"next"}}),
                ]);
                let (owner, sent) = fixture(events);
                let mut request = request(json!([]));
                *request.uri_mut() = uri.parse().unwrap();
                owner.0.cached.lock().unwrap().as_mut().unwrap().uri = uri
                    .replacen("https:", "wss:", 1)
                    .replacen("http:", "ws:", 1);
                let mut stream = owner
                    .open(&request, None)
                    .await
                    .unwrap()
                    .unwrap()
                    .into_body();
                if let Some(prelude) = prelude {
                    assert_eq!(
                        stream.next().await.unwrap().unwrap(),
                        format!("data: {prelude}\n\n")
                    );
                }
                let baseline = rig::error::ProviderError::from_provider_body(event.to_string());
                let error = match stream.next().await.unwrap() {
                    Ok(bytes) => {
                        assert_eq!(bytes, format!("data: {event}\n\n"));
                        baseline.clone()
                    }
                    Err(error) => error.into(),
                };
                assert_eq!(codex_rejection(&error).is_some(), confirmed, "{uri}");
                assert!(stream.next().await.is_none());
                assert_eq!(sent.lock().unwrap().len(), 1);
                assert!(owner.0.cached.lock().unwrap().is_none());
                assert!(!owner.0.busy.load(Ordering::Acquire));
                assert!(!owner.0.fallback.load(Ordering::Relaxed));
                let facts = error::error_facts(&error);
                let expected = error::error_facts(&baseline);
                assert_eq!(
                    (facts.kind, facts.retryable),
                    (expected.kind, expected.retryable)
                );
                let message = error::failure_message(&error, &facts, "chatgpt", None);
                assert_eq!(
                    message,
                    match (confirmed, event["type"].as_str()) {
                        (true, Some("error")) => format!("Codex error: {reason}"),
                        (true, Some("response.failed")) => reason.to_owned(),
                        _ => format!("Codex request failed: {reason}"),
                    }
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn transport_failure_after_first_event_is_not_replayed() {
        use rig::ws_client::CloseFrame;

        const ABNORMAL_CLOSE: u16 = 1006;
        let close = |code, reason: &str| CloseFrame {
            code,
            reason: reason.into(),
        };
        for (close_frame, stall_after_events, reason) in [
            (None, false, "WebSocket closed"),
            (None, true, "WebSocket idle timeout"),
            (
                Some(close(MESSAGE_TOO_BIG, "")),
                false,
                "WebSocket closed 1009 message too big",
            ),
            (
                Some(close(ABNORMAL_CLOSE, "connection lost")),
                false,
                "WebSocket closed 1006 connection lost",
            ),
        ] {
            let mut events = VecDeque::from([Frame::Text(
                json!({"type":"response.created", "response":{"id":"next"}}).to_string(),
            )]);
            let baseline = close_frame.map(|frame| {
                events.push_back(Frame::Close(Some(frame.clone())));
                let error = http_client::Error::transient(SocketClosed(Some(frame))).into();
                error::error_facts(&error)
            });
            let (owner, sent) = fixture(vec![]);
            owner.0.cached.lock().unwrap().as_mut().unwrap().socket = Box::new(Socket {
                events,
                sent: sent.clone(),
                stall_after_events,
                stall_write: false,
            });
            let mut stream = owner
                .open(&request(json!([])), None)
                .await
                .unwrap()
                .unwrap()
                .into_body();
            assert!(stream.next().await.unwrap().is_ok());
            let error: rig::error::ProviderError = stream.next().await.unwrap().unwrap_err().into();
            let facts = error::error_facts(&error);
            let message = error::failure_message(&error, &facts, "openai-codex", None);
            assert_eq!(message, format!("Codex WebSocket stream failed: {reason}"));
            if let Some(baseline) = baseline {
                assert_eq!(facts.kind, baseline.kind);
                assert_eq!(facts.retryable, baseline.retryable);
            } else {
                assert!(facts.retryable);
            }
            assert_eq!(sent.lock().unwrap().len(), 1);
            assert!(owner.0.cached.lock().unwrap().is_none());
            assert!(owner.0.fallback.load(Ordering::Relaxed));
        }
    }
}
