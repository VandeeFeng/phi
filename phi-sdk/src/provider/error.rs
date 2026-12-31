use http::StatusCode;
use regex::Regex;
use rig::error::{ErrorKind, ProviderError as CompletionError};
use serde_json::Value;
use std::{error::Error, io, sync::LazyLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderErrorKind {
    Authentication,
    AccessDenied,
    RateLimited,
    Unavailable,
    Rejected,
    InvalidResponse,
    InvalidRequest,
    Unknown,
}

#[derive(Debug)]
pub(crate) struct ProviderErrorFacts {
    pub(crate) kind: ProviderErrorKind,
    pub(crate) status: Option<u16>,
    pub(crate) context_overflow: bool,
    pub(crate) retry_after: Option<std::time::Duration>,
    pub(crate) retryable: bool,
    detail: Option<Value>,
}

fn detail_message(detail: &Value) -> Option<&str> {
    detail.get("message").unwrap_or(detail).as_str()
}

pub(super) fn rejects_cache_control(error: &CompletionError) -> bool {
    if error.provider_response_status() != Some(StatusCode::BAD_REQUEST) {
        return false;
    }
    let Some(body) = error
        .provider_response_body()
        .filter(|body| body.len() <= 16 * 1024)
    else {
        return false;
    };
    if let Ok(payload) = serde_json::from_str::<Value>(body) {
        if let Some(details) = payload.get("detail").and_then(Value::as_array) {
            return !details.is_empty()
                && details.iter().all(|detail| {
                    detail
                        .get("loc")
                        .and_then(Value::as_array)
                        .is_some_and(|path| match path.as_slice() {
                            [root, field] => root == "body" && field == "cache_control",
                            [root, section, index, field] => {
                                root == "body"
                                    && (section == "tools" || section == "system")
                                    && index.is_u64()
                                    && field == "cache_control"
                            }
                            [root, messages, message, content, block, field] => {
                                root == "body"
                                    && messages == "messages"
                                    && message.is_u64()
                                    && content == "content"
                                    && block.is_u64()
                                    && field == "cache_control"
                            }
                            _ => false,
                        })
                        && detail.get("type").and_then(Value::as_str) == Some("extra_forbidden")
                });
        }
        return detail_message(payload.get("error").unwrap_or(&payload))
            .is_some_and(|message| CACHE_FIELD_REJECTION.is_match(message.trim()));
    }
    CACHE_FIELD_REJECTION.is_match(body.trim())
}

static CACHE_FIELD_REJECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?ix) ^(?:
        (?:(?:tools|system)\.\d+\.|messages\.\d+\.content\.\d+\.)?["'`]?cache_control["'`]?\s*:\s*(?:extra\ inputs\ are\ not\ permitted|unknown\ field|not\ supported)
        | (?:unexpected|unknown|unrecognized|unsupported)\s+(?:request\s+)?(?:field|parameter)\s*[:=]?\s*["'`]?cache_control["'`]?
        | ["'`]?cache_control["'`]?\s+is\s+not\s+supported
    )[.!]?$"#).expect("valid cache field rejection regex")
});

pub(crate) fn error_facts(error: &CompletionError) -> ProviderErrorFacts {
    use ProviderErrorKind::*;

    let error = super::transport::codex_rejection(error).map_or(error, |(source, _)| source);
    let status = error.provider_response_status();
    let detail = error
        .provider_response()
        .and_then(|response| response.envelope_json())
        .or_else(|| error.provider_response_json().ok().flatten())
        .map(|mut payload| payload.get_mut("error").map(Value::take).unwrap_or(payload));
    let context_overflow = is_context_overflow(error);
    let (kind, retryable) =
        if super::auth::is_authorization_error(error) || status == Some(StatusCode::UNAUTHORIZED) {
            (Authentication, false)
        } else if status == Some(StatusCode::FORBIDDEN) {
            (AccessDenied, false)
        } else if let Some(response) = error.provider_response() {
            classify_response(response, detail.as_ref())
        } else {
            classify_error(error)
        };
    let exhausted = detail.as_ref().is_some_and(is_codex_usage_limit);
    ProviderErrorFacts {
        kind,
        status: status.map(|status| status.as_u16()),
        context_overflow,
        retry_after: retry_after(error, detail.as_ref()),
        retryable: retryable && !context_overflow && !exhausted,
        detail,
    }
}

fn classify_error(error: &CompletionError) -> (ProviderErrorKind, bool) {
    use ProviderErrorKind::*;

    let fallback = match error.kind() {
        ErrorKind::Http | ErrorKind::Timeout => Unavailable,
        ErrorKind::ProviderResponse => Rejected,
        ErrorKind::Json | ErrorKind::Response => InvalidResponse,
        ErrorKind::Url | ErrorKind::Request => InvalidRequest,
        _ => Unknown,
    };
    let message = match error {
        CompletionError::Truncated | CompletionError::Stalled(_) => return (Unavailable, true),
        CompletionError::Http(transport) if super::transport::is_protocol_error(transport) => {
            return (InvalidResponse, false);
        }
        CompletionError::Http(transport) => return (Unavailable, retryable_transport(transport)),
        CompletionError::Response(message) | CompletionError::Provider(message) => message,
        CompletionError::Relayed(report) => {
            return (fallback, retryable_text(&report.message));
        }
        _ => return (fallback, false),
    };
    if TERMINAL_LIMIT.is_match(message) {
        return (Rejected, false);
    }
    match transient_text_kind(message) {
        Some(kind) => (kind, true),
        None => (fallback, RETRY_TEXT_HINT.is_match(message)),
    }
}

pub(crate) fn failure_message(
    error: &CompletionError,
    facts: &ProviderErrorFacts,
    provider_id: &str,
    api: Option<super::ProviderApi>,
) -> String {
    use super::ProviderApi;

    if let Some((rejection, kind)) = super::transport::codex_rejection(error) {
        let reason = failure_reason(rejection, facts).unwrap_or_else(|| "generation failed".into());
        return match kind {
            super::transport::RejectionKind::Error => format!("Codex error: {reason}"),
            super::transport::RejectionKind::ResponseFailed => reason,
        };
    }
    let stream_ended = matches!(error, CompletionError::Truncated)
        || matches!(error, CompletionError::Http(transport)
            if matches!(transport.as_ref(), rig::http_client::Error::StreamEnded));
    if stream_ended {
        match api {
            Some(ProviderApi::OpenAiResponses) => {
                return "OpenAI Responses stream ended before a terminal response event".into();
            }
            Some(ProviderApi::OpenAiCodexResponses) => {
                return "Codex stream ended without a stop reason".into();
            }
            _ => {}
        }
    }
    if let CompletionError::Http(transport) = error {
        return transport_diagnostic(transport);
    }
    let reason = failure_reason(error, facts);
    let reason = reason.as_deref().unwrap_or("generation failed");
    if api == Some(ProviderApi::OpenAiCodexResponses)
        || (api.is_none() && matches!(provider_id, "openai-codex" | "chatgpt"))
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs_f64());
        let usage = codex_usage_notice(facts, now);
        return format!(
            "Codex request failed: {}",
            usage.as_deref().unwrap_or(reason)
        );
    }
    match provider_id {
        "" => reason.into(),
        "openai" => format!("OpenAI error: {reason}"),
        provider => format!("{provider} error: {reason}"),
    }
}

fn is_codex_usage_limit(detail: &Value) -> bool {
    let code = detail
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .or_else(|| detail.get("type").and_then(Value::as_str));
    code.is_some_and(|code| {
        ["usage_limit_reached", "usage_not_included"]
            .iter()
            .any(|known| code.eq_ignore_ascii_case(known))
    })
}

fn codex_usage_notice(facts: &ProviderErrorFacts, now: Option<f64>) -> Option<String> {
    let status = facts.status?;
    let detail = facts.detail.as_ref()?;
    let plan = detail
        .get("plan_type")
        .and_then(Value::as_str)
        .filter(|plan| {
            !plan.is_empty()
                && plan.len() <= 32
                && plan
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                && !SENSITIVE_VALUE.is_match(plan)
        });
    let reset = detail
        .get("resets_at")
        .and_then(Value::as_i64)
        .filter(|reset| *reset > 0);
    // A bare 429 can be a short throttle or a gateway error, not a plan limit.
    if !is_codex_usage_limit(detail)
        && (status != StatusCode::TOO_MANY_REQUESTS.as_u16() || (plan.is_none() && reset.is_none()))
    {
        return None;
    }

    let mut notice = "You have hit your ChatGPT usage limit".to_owned();
    if let Some(plan) = plan {
        notice.push_str(&format!(" ({} plan)", plan.to_ascii_lowercase()));
    }
    notice.push('.');
    if let (Some(reset), Some(now)) = (reset, now) {
        let minutes = ((reset as f64 - now) / 60.0).round().max(0.0) as u64;
        notice.push_str(&format!(" Try again in ~{minutes} min."));
    }
    Some(notice)
}

fn failure_reason(error: &CompletionError, facts: &ProviderErrorFacts) -> Option<String> {
    const AUTHENTICATION_FAILED: &str = "authentication failed; check provider credentials";
    let authentication = matches!(
        facts.kind,
        ProviderErrorKind::Authentication | ProviderErrorKind::AccessDenied
    );
    if let Some(response) = error.provider_response() {
        let fallback = match facts.kind {
            ProviderErrorKind::Authentication | ProviderErrorKind::AccessDenied => {
                AUTHENTICATION_FAILED
            }
            ProviderErrorKind::RateLimited => "rate limit reached; try again later",
            ProviderErrorKind::Unavailable => "provider temporarily unavailable; try again later",
            _ => "provider rejected the request",
        };
        let message = facts
            .detail
            .as_ref()
            .and_then(detail_message)
            .and_then(response_message);
        if message.is_some() {
            return message;
        }
        let code = response.machine_code().filter(|code| {
            !code.is_empty()
                && code.len() <= 64
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
                && !SENSITIVE_VALUE.is_match(code)
        });
        return Some(match (code, facts.status) {
            (Some(code), _) => format!("{fallback} ({code})"),
            (None, Some(status)) => format!("{fallback} (HTTP {status})"),
            (None, None) => fallback.into(),
        });
    }
    if authentication {
        return Some(AUTHENTICATION_FAILED.into());
    }
    match error {
        CompletionError::Response(message) | CompletionError::Provider(message) => {
            response_message(message)
        }
        CompletionError::Truncated => Some("the reply ended before the provider ended it".into()),
        CompletionError::Stalled(idle) => Some(format!(
            "the streamed reply sent nothing for {}s",
            idle.as_secs_f64()
        )),
        _ => None,
    }
}

fn error_causes<'a>(
    cause: Option<&'a (dyn Error + 'static)>,
) -> impl Iterator<Item = &'a (dyn Error + 'static)> {
    const MAX_CAUSE_DEPTH: usize = 5;
    std::iter::successors(cause, |&cause| cause.source()).take(MAX_CAUSE_DEPTH)
}

pub(super) fn record_codex_socket_failure(
    transport: &rig::http_client::Error,
    phase: &'static str,
    fallback_transport: Option<&'static str>,
    request_bytes: usize,
) {
    tracing::debug!(
        phase,
        fallback_transport,
        request_bytes,
        reason = %transport_diagnostic(transport),
        "Codex WebSocket transport failure"
    );
}

fn transport_diagnostic(transport: &rig::http_client::Error) -> String {
    if super::transport::is_protocol_error(transport) {
        return transport
            .source()
            .and_then(|source| response_message(&source.to_string()))
            .unwrap_or_else(|| "Invalid Codex WebSocket JSON".into());
    }
    if matches!(transport, rig::http_client::Error::StreamEnded) {
        return "Stream ended before a terminal response event".into();
    }
    let mut cause = transport.source();
    let outer = super::transport::websocket_failure(transport)
        .map(|(phase, _)| phase)
        .unwrap_or_else(|| {
            match cause.and_then(|source| source.downcast_ref::<reqwest::Error>()) {
                Some(source) if source.is_timeout() => "Request timed out",
                Some(source) if source.is_body() || source.is_decode() => {
                    "Error reading response body"
                }
                _ => "Connection error",
            }
        });
    // reqwest's outer Display includes the request URL; use its type, not that text.
    if cause.is_some_and(|source| source.is::<reqwest::Error>()) {
        cause = cause.and_then(Error::source);
    }
    let Some(deepest) = error_causes(cause).last() else {
        return outer.into();
    };
    let raw = deepest.to_string();
    let detail = raw.trim();
    if detail.is_empty() || outer.contains(detail) {
        return outer.into();
    }
    response_message(&format!("{outer}: {detail}")).unwrap_or_else(|| outer.into())
}

static NETWORK_LOCATOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s<>\"']+"#).expect("valid network locator regex")
});

static SENSITIVE_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?xi)
        (?P<label>\b(?:authorization|proxy-authorization|(?:x-)?api[\x20_-]?key|
            (?:access|refresh|id|oauth|session)[\x20_-]token|client[\x20_-]secret|
            authorization[\x20_-]code|code[\x20_-]verifier|
            (?:chatgpt-)?(?:account|organization|org|user)[\x20_-]id)\b["']?\s*[:=]\s*)
            (?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|
                (?:(?:bearer|basic)\s+)?[a-z0-9_~+/%=-]+(?:\.[a-z0-9_~+/%=-]+)*)
        | \bbearer\s+[a-z0-9._~+/%=-]{20,}
        | \beyJ[a-z0-9_-]+\.[a-z0-9_-]+\.[a-z0-9_-]+
        | \bsk-[a-z0-9_-]{8,}
        | [a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,}\b
    "#,
    )
    .expect("valid sensitive value regex")
});

fn response_message(message: &str) -> Option<String> {
    const MAX_MESSAGE_CHARS: usize = 512;
    let text = message
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect::<String>();
    if text.trim().is_empty() {
        return None;
    }
    // Redact before truncation so a credential at the boundary is not exposed in part.
    let text = NETWORK_LOCATOR.replace_all(&text, "[redacted]");
    let redacted = SENSITIVE_VALUE.replace_all(&text, "${label}[redacted]");
    Some(redacted.chars().take(MAX_MESSAGE_CHARS).collect())
}

const ANTHROPIC_OVERLOADED: u16 = 529;

fn classify_response(
    response: &rig::ProviderResponseError,
    detail: Option<&Value>,
) -> (ProviderErrorKind, bool) {
    use ProviderErrorKind::*;

    if response.refusal {
        return (Rejected, false);
    }
    const FINAL_CODES: &[&str] = &[
        "invalid_api_key",
        "authentication_error",
        "permission_error",
        "invalid_request_error",
        "context_length_exceeded",
        "invalid_prompt",
    ];
    const ZAI_PLAN_LIMIT: u64 = 1308;
    let codes = response.code.as_deref().into_iter().chain(
        ["code", "status", "type"]
            .into_iter()
            .filter_map(|key| detail?.get(key)?.as_str().filter(|code| !code.is_empty())),
    );
    let text = detail.map_or(Some(response.body.as_str()), detail_message);
    let mut evidence = codes.clone().chain(text);
    let quota_exhausted = response.status == Some(StatusCode::TOO_MANY_REQUESTS)
        && matches!(
            detail.and_then(|detail| detail.get("code")?.as_str()),
            Some("credit_balance_exhausted" | "organization_usage_limit_exceeded")
        );
    let exhausted_plan = quota_exhausted
        || codes.clone().any(|code| code.parse() == Ok(ZAI_PLAN_LIMIT))
        || detail.and_then(|value| value.get("code")?.as_u64()) == Some(ZAI_PLAN_LIMIT)
        || evidence.clone().any(|text| TERMINAL_LIMIT.is_match(text));
    const CLOUDFLARE_UNKNOWN_ERROR: u16 = 520;
    const CLOUDFLARE_TIMEOUT: u16 = 524;
    let status_class = match response.status {
        Some(StatusCode::TOO_MANY_REQUESTS) if !exhausted_plan => Some((RateLimited, true)),
        Some(
            StatusCode::REQUEST_TIMEOUT
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT,
        ) => Some((Unavailable, true)),
        Some(status) if status.is_server_error() => Some((
            Unavailable,
            matches!(
                status.as_u16(),
                CLOUDFLARE_UNKNOWN_ERROR | CLOUDFLARE_TIMEOUT | ANTHROPIC_OVERLOADED
            ),
        )),
        Some(status) if status.is_client_error() => Some((Rejected, false)),
        _ => None,
    };
    if exhausted_plan
        || codes.clone().any(|code| {
            FINAL_CODES
                .iter()
                .any(|final_code| code.eq_ignore_ascii_case(final_code))
        })
    {
        return (status_class.map_or(Rejected, |(kind, _)| kind), false);
    }
    if let Some((kind, retryable)) = status_class {
        return (kind, retryable || evidence.any(has_retry_signal));
    }
    let text_kind = evidence.clone().find_map(transient_text_kind);
    if response.is_retryable() {
        return (text_kind.unwrap_or(Unavailable), true);
    }
    if response.transient == Some(false) {
        return (Rejected, false);
    }
    match text_kind {
        Some(kind) => (kind, true),
        None => (
            Rejected,
            evidence.any(|text| RETRY_TEXT_HINT.is_match(text)),
        ),
    }
}

// Text is a fallback for unrecognized structured provider errors.
static NETWORK_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:upstream[_ -]stream[_ -]read[_ -]error|upstream[_ -]request[_ -]failed|",
        r"upstream[_ -]connect(?:[_ -]error)?|reset before headers|unable to forward upstream|",
        r"exceeded request buffer limit while retrying upstream|network[_ -]error|",
        r"connection[_ -](?:error|refused|lost|closed|reset|timed out)|other side closed|",
        r"fetch failed|getaddrinfo|",
        r"ECONNRESET|ECONNABORTED|ECONNREFUSED|ETIMEDOUT|EPIPE|ENOTFOUND|EAI_AGAIN|",
        r"socket hang up|socket connection was closed|(?:request|stream|read|connect) (?:timed? out|timeout)|",
        r"websocket[_ -](?:closed|error|connection[_ -]limit[_ -]reached)|",
        r"http/?2 (?:stream failed|request did not get a response)|",
        r"stream (?:was interrupted|ended without|ended before (?:message_stop|a terminal response event|response\.completed)|",
        r"disconnected before completion|closed before response\.completed)|",
        r"cut short after the reply had begun|pending stream has been canceled)\b|",
        r"\brequest to \S+ failed, reason:|",
        r"^\s*(?:terminated|timed? out|timeout)\s*\.?\s*$",
    ))
    .expect("valid network failure regex")
});

static TERMINAL_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)GoUsageLimitError|FreeUsageLimitError|Monthly usage limit reached|available balance|",
        r"insufficient_quota|out of budget|quota[_ -]exceeded|billing|subscription_sharing_usage_limit_exceeded|",
        r"subscription_sharing_workplace_individual_usage_limit_exceeded|",
        r#""code"\s*:\s*"?1308(?:[^0-9]|$)"#,
    ))
    .expect("valid terminal limit regex")
});

static THROTTLE_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:rate[_ -]?limit(?:ed|[_ -](?:error|exceeded|reached))?|too[_ -]many[_ -]requests|resource[_ -]?exhausted)\b")
        .expect("valid throttle failure regex")
});

static TRANSIENT_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:(?:server[_ -]is[_ -])?overloaded(?:_error)?|server[_ -]busy|servers are currently busy|",
        r"currently experiencing high demand|model is at capacity|",
        r"service[_ -](?:is[_ -])?(?:temporarily[_ -])?unavailable(?:_error)?|",
        r"(?:internal[_ -])?server[_ -]error|internal[_ -]error|",
        r"provider returned (?:an )?error|subscription_sharing_(?:usage|user)_unavailable|",
        r"retry delay|you can retry your request|try your request again|please retry your request)\b",
    ))
    .expect("valid transient failure regex")
});

fn transient_text_kind(text: &str) -> Option<ProviderErrorKind> {
    if THROTTLE_FAILURE.is_match(text) {
        Some(ProviderErrorKind::RateLimited)
    } else if TRANSIENT_FAILURE.is_match(text) || NETWORK_FAILURE.is_match(text) {
        Some(ProviderErrorKind::Unavailable)
    } else {
        None
    }
}

fn has_retry_signal(text: &str) -> bool {
    transient_text_kind(text).is_some() || RETRY_TEXT_HINT.is_match(text)
}

fn retryable_text(text: &str) -> bool {
    !TERMINAL_LIMIT.is_match(text) && has_retry_signal(text)
}

fn retryable_transport(transport: &rig::http_client::Error) -> bool {
    if let Some((_, source)) = super::transport::websocket_failure(transport) {
        return retryable_transport(source);
    }
    match transport {
        rig::http_client::Error::StreamEnded => true,
        rig::http_client::Error::Transient(source) | rig::http_client::Error::Permanent(source) => {
            let Some(reqwest) = source.downcast_ref::<reqwest::Error>() else {
                return retryable_text(&source.to_string());
            };
            // A cut HTTP body can be a reqwest decode error, not a body error.
            reqwest.is_body()
                || reqwest.is_timeout()
                || reqwest.is_connect()
                || error_causes(reqwest.source()).any(|cause| {
                    if cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::UnexpectedEof)
                    {
                        return true;
                    }
                    let detail = cause.to_string();
                    detail.contains("end of file before message length reached")
                        || retryable_text(&detail)
                })
        }
        _ => false,
    }
}

// Pi also retries these loose text hints; they do not establish a diagnostic kind.
static RETRY_TEXT_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:^|[^a-z0-9])(?:429|500|502|503|504|520|524)(?:[^a-z0-9]|$)|",
        r"\b(?:timed? out|timeout|terminated|ended without)\b",
    ))
    .expect("valid retry text hint regex")
});

fn retry_after(
    error: &CompletionError,
    detail: Option<&serde_json::Value>,
) -> Option<std::time::Duration> {
    let header = |name: &str| {
        error
            .provider_response_headers()
            .and_then(|headers| headers.get(name))
            .map(|value| value.to_str().ok())
            .or_else(|| detail?.get("headers")?.get(name).map(Value::as_str))
    };
    let millis = header("retry-after-ms");
    let seconds = header("retry-after");
    if millis.is_none() && seconds.is_none() {
        error.provider_response_body()?;
        return error
            .report()
            .retry_after(std::time::SystemTime::now())
            .filter(valid_retry_delay);
    }
    parse_retry_headers(millis.flatten(), seconds.flatten())
}

fn valid_retry_delay(delay: &std::time::Duration) -> bool {
    u64::try_from(delay.as_millis()).is_ok()
        && std::time::Instant::now().checked_add(*delay).is_some()
}

pub(super) fn parse_retry_headers(
    millis: Option<&str>,
    seconds: Option<&str>,
) -> Option<std::time::Duration> {
    for (value, units_per_second) in [(millis, 1000.0), (seconds, 1.0)] {
        if let Some(delay) = value
            .and_then(|value| value.parse::<f64>().ok())
            .and_then(|value| std::time::Duration::try_from_secs_f64(value / units_per_second).ok())
            .filter(valid_retry_delay)
        {
            return Some(delay);
        }
    }
    let date = chrono::DateTime::parse_from_rfc2822(seconds?).ok()?;
    (date.with_timezone(&chrono::Utc) - chrono::Utc::now())
        .to_std()
        .ok()
        .filter(valid_retry_delay)
}

fn is_context_overflow(error: &CompletionError) -> bool {
    let response = error.provider_response();
    if response.is_some_and(|response| response.refusal) {
        return false;
    }
    if response
        .and_then(|response| response.status)
        .is_some_and(|status| {
            !status.is_success()
                && !matches!(
                    status,
                    StatusCode::BAD_REQUEST
                        | StatusCode::PAYLOAD_TOO_LARGE
                        | StatusCode::UNPROCESSABLE_ENTITY
                )
        })
    {
        return false;
    }
    let evidence = error.provider_response_body().or(match error {
        CompletionError::Response(message) => Some(message.as_str()),
        _ => None,
    });
    let Some(evidence) = evidence else {
        return false;
    };
    let message = evidence.to_lowercase();
    if ["rate limit", "too many requests", "throttling"]
        .iter()
        .any(|text| message.contains(text))
    {
        return false;
    }
    let code = response.and_then(|response| response.code.as_deref());
    ["context_length_exceeded", "model_context_window_exceeded"]
        .iter()
        .any(|overflow| {
            code.is_some_and(|code| code.eq_ignore_ascii_case(overflow))
                || message.contains(overflow)
        })
        || [
            "prompt is too long",
            "prompt too long",
            "exceeds the context window",
            "maximum context length",
            "exceeds the available context size",
        ]
        .iter()
        .any(|text| message.contains(text))
        || (message.contains("input token count") && message.contains("exceeds the maximum"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn retry_text_fallback_preserves_terminal_evidence() {
        for (status, text, expected) in [
            (StatusCode::BAD_REQUEST, "connection closed", true),
            (StatusCode::NOT_IMPLEMENTED, "unsupported operation", false),
            (StatusCode::UNAUTHORIZED, "connection closed", false),
            (
                StatusCode::OK,
                r#"{"error":{"code":"billing_error","message":"Connection closed"}}"#,
                false,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"billing_error","message":"Try again later"}}"#,
                false,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":{"code":"server_busy","message":"Billing has been suspended"}}"#,
                false,
            ),
            (StatusCode::TOO_MANY_REQUESTS, "HTTP quota_exceeded", false),
            (
                StatusCode::TOO_MANY_REQUESTS,
                "Monthly usage limit reached",
                false,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"429: {"code":1308}"#,
                false,
            ),
            (StatusCode::TOO_MANY_REQUESTS, r#"{"code":13080}"#, true),
            (StatusCode::TOO_MANY_REQUESTS, "usage_limit_reached", true),
        ] {
            let error = CompletionError::from_http_response(status, text);
            assert_eq!(error_facts(&error).retryable, expected, "{text}");
        }
        for (text, expected) in [
            ("model is at capacity", true),
            ("upstream returned 503", true),
            ("request_id=abc503", false),
            ("5030 bytes", false),
            ("The operation timed out", true),
            ("The request was terminated by policy", true),
            ("read ECONNRESET", true),
            ("socket_ECONNRESET_extra", false),
            ("response ended without a finish marker", true),
            (r#"429: {"code":1308}"#, false),
            (r#"429: {"code":13080}"#, true),
            ("", false),
            ("insufficient_quota: retry delay", false),
        ] {
            let error = CompletionError::Response(text.into());
            assert_eq!(error_facts(&error).retryable, expected, "{text}");
        }
    }

    #[test]
    fn diagnostic_preserves_provider_text_except_sensitive_values() {
        let raw = " \tError: Codex error: login expired\u{7}\n\u{1b} ";
        assert_eq!(
            response_message(raw).as_deref(),
            Some(" \tError: Codex error: login expired\n ")
        );
        assert_eq!(
            response_message("Sign in again: refresh_token=fixture-refresh; user@example.com; eyJfixture.encoded.signature").as_deref(),
            Some("Sign in again: refresh_token=[redacted]; [redacted]; [redacted]")
        );
    }

    #[test]
    fn diagnostic_prefers_detail_then_code_then_status() {
        for (error, expected) in [
            (
                CompletionError::from_provider_body(
                    r#"{"type":"error","message":"The usage limit has been reached","code":"usage_limit_reached","detail":"not for display"}"#,
                ),
                "Codex request failed: The usage limit has been reached",
            ),
            (
                CompletionError::from_http_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    r#"{"error":{"message":" ","code":"rate_limit_exceeded"}}"#,
                ),
                "Codex request failed: rate limit reached; try again later (rate_limit_exceeded)",
            ),
            (
                CompletionError::from_http_response(
                    StatusCode::BAD_GATEWAY,
                    "<html>unexpected proxy response</html>",
                ),
                "Codex request failed: provider temporarily unavailable; try again later (HTTP 502)",
            ),
        ] {
            assert_eq!(
                failure_message(&error, &error_facts(&error), "openai-codex", None),
                expected
            );
        }
    }

    #[test]
    fn cache_rejection_requires_cache_field() {
        for (body, expected) in [
            ("Unknown field: cache_control", true),
            (
                r#"{"error":{"message":"cache_control is not supported"}}"#,
                true,
            ),
            (
                r#"{"detail":[{"loc":["body","cache_control"],"type":"extra_forbidden"}]}"#,
                true,
            ),
            (r#"{"error":{"message":"max_tokens is invalid"}}"#, false),
            (
                r#"{"error":{"message":"tools.0.cache_control: Extra inputs are not permitted"}}"#,
                true,
            ),
            (
                r#"{"detail":[{"loc":["body","messages",0,"content",0,"cache_control"],"type":"extra_forbidden"}]}"#,
                true,
            ),
            (
                r#"{"detail":[{"loc":["body","messages",0,"cache_control"],"type":"extra_forbidden"}]}"#,
                false,
            ),
            (
                r#"{"detail":[{"loc":["body","cache_control"],"type":"extra_forbidden"},{"loc":["body","model"],"type":"missing"}]}"#,
                false,
            ),
            (r#"{"detail":[]}"#, false),
        ] {
            let error = CompletionError::from_http_response(StatusCode::BAD_REQUEST, body);
            assert_eq!(rejects_cache_control(&error), expected, "{body}");
        }
        let body = "Unknown field: cache_control";
        for error in [
            CompletionError::from_http_response(StatusCode::UNPROCESSABLE_ENTITY, body),
            CompletionError::from_provider_body(body),
            CompletionError::from_http_response(
                StatusCode::BAD_REQUEST,
                format!("{body}{:16384}", ""),
            ),
        ] {
            assert!(!rejects_cache_control(&error));
        }
    }

    #[test]
    fn codex_retry_excludes_known_usage_limits_only() {
        for (body, retryable) in [
            (r#"{"error":{"code":"usage_limit_reached"}}"#, false),
            (r#"{"error":{"type":"usage_not_included"}}"#, false),
            (r#"{"error":{"code":"rate_limit_exceeded"}}"#, true),
            ("", true),
        ] {
            let error = CompletionError::from_http_response(StatusCode::TOO_MANY_REQUESTS, body);
            let facts = error_facts(&error);
            assert_eq!(facts.retryable, retryable, "{body}");
            assert_eq!(facts.kind, ProviderErrorKind::RateLimited);
        }
    }

    #[test]
    fn http_429_quota_codes_are_terminal() {
        for code in [
            "credit_balance_exhausted",
            "organization_usage_limit_exceeded",
        ] {
            let body = serde_json::json!({"error": {"code": code, "type": "rate_limit_exceeded"}});
            let error = CompletionError::from_http_response(
                StatusCode::TOO_MANY_REQUESTS,
                body.to_string(),
            );
            let facts = error_facts(&error);
            assert!(!facts.retryable, "{body}");
            assert_eq!(codex_usage_notice(&facts, None), None, "{body}");

            let type_only = serde_json::json!({"error": {"type": code}});
            let error = CompletionError::from_http_response(
                StatusCode::TOO_MANY_REQUESTS,
                type_only.to_string(),
            );
            assert!(error_facts(&error).retryable, "{type_only}");

            let error = CompletionError::from_http_response(
                StatusCode::SERVICE_UNAVAILABLE,
                body.to_string(),
            );
            assert!(error_facts(&error).retryable, "{body}");
        }
    }

    #[test]
    fn codex_usage_notice_uses_only_valid_server_metadata() {
        let now = 1_800_000_000.0;
        for (body, expected) in [
            (
                r#"{"error":{"code":"usage_limit_reached","plan_type":"Plus","resets_at":1800001771}}"#,
                Some("You have hit your ChatGPT usage limit (plus plan). Try again in ~30 min."),
            ),
            (
                r#"{"error":{"code":"usage_limit_reached","plan_type":"https://internal","resets_at":"unknown"}}"#,
                Some("You have hit your ChatGPT usage limit."),
            ),
            (
                r#"{"error":{"type":"usage_not_included","resets_at":1799999900}}"#,
                Some("You have hit your ChatGPT usage limit. Try again in ~0 min."),
            ),
            (r#"{"error":{"code":"rate_limit_exceeded"}}"#, None),
        ] {
            let error = CompletionError::from_http_response(StatusCode::TOO_MANY_REQUESTS, body);
            let facts = error_facts(&error);
            assert_eq!(codex_usage_notice(&facts, Some(now)).as_deref(), expected);
        }

        let error = CompletionError::from_http_response(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"code":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"Plus"}}"#,
        );
        assert_eq!(
            failure_message(&error, &error_facts(&error), "openai-codex", None),
            "Codex request failed: You have hit your ChatGPT usage limit (plus plan)."
        );
        assert_eq!(
            failure_message(&error, &error_facts(&error), "openai", None),
            "OpenAI error: The usage limit has been reached"
        );
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..Default::default()
        })]
        #[test]
        fn diagnostic_bounds_text_after_redacting_credentials(
            prefix in 480usize..540,
            credential in "[a-z0-9]{8,40}",
        ) {
            let raw = format!("{} sk-fixture-{credential}.", "界".repeat(prefix));
            let message = response_message(&raw).unwrap();
            prop_assert!(message.chars().count() <= 512);
            prop_assert!(!message.contains("sk-"));
        }

        #[test]
        fn server_failures_never_trigger_context_compaction(
            status in 500u16..600,
            detail in ".{0,128}",
        ) {
            let status = StatusCode::from_u16(status).unwrap();
            let body = format!("context_length_exceeded: {detail}");
            let error = CompletionError::from_http_response(status, body);
            let facts = error_facts(&error);
            prop_assert_eq!(facts.kind, ProviderErrorKind::Unavailable);
            prop_assert_eq!(facts.status, Some(status.as_u16()));
            prop_assert!(!facts.context_overflow);
        }
    }

    #[test]
    fn status_classification_preserves_provider_evidence() {
        for (status, expected) in [
            (StatusCode::UNAUTHORIZED, ProviderErrorKind::Authentication),
            (StatusCode::FORBIDDEN, ProviderErrorKind::AccessDenied),
            (
                StatusCode::TOO_MANY_REQUESTS,
                ProviderErrorKind::RateLimited,
            ),
            (StatusCode::REQUEST_TIMEOUT, ProviderErrorKind::Unavailable),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                ProviderErrorKind::Unavailable,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                ProviderErrorKind::Unavailable,
            ),
            (StatusCode::BAD_REQUEST, ProviderErrorKind::Rejected),
        ] {
            let error = CompletionError::from_http_response(status, "provider failure");
            let facts = error_facts(&error);
            assert_eq!(facts.kind, expected);
            assert_eq!(facts.status, Some(status.as_u16()));
            assert!(!facts.context_overflow);
            assert_eq!(error.provider_response_body(), Some("provider failure"));
        }
    }

    #[test]
    fn http_overload_is_retryable_without_response_body() {
        let status = StatusCode::from_u16(ANTHROPIC_OVERLOADED).unwrap();
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("3"),
        );
        let error =
            CompletionError::from_http_response(status, "").with_response_headers(Some(headers));
        let facts = error_facts(&error);
        assert_eq!(facts.kind, ProviderErrorKind::Unavailable);
        assert_eq!(facts.status, Some(status.as_u16()));
        assert!(facts.retryable);
        assert_eq!(facts.retry_after, Some(std::time::Duration::from_secs(3)));
    }

    #[test]
    fn stream_overload_is_retryable_without_http_status() {
        let body = r#"{"type":"error","sequence_number":3,"error":{"message":"Our servers are currently overloaded. Please try again later.","type":"service_unavailable_error","param":null,"code":"server_is_overloaded","headers":{"retry-after":"309","retry-after-ms":"309000"}}}"#;
        for error in [
            CompletionError::from_http_response(StatusCode::OK, body),
            CompletionError::from_provider_body(body),
        ] {
            let facts = error_facts(&error);
            assert_eq!(facts.kind, ProviderErrorKind::Unavailable);
            assert!(facts.retryable);
            assert_eq!(facts.retry_after, Some(std::time::Duration::from_secs(309)));
            assert!(!facts.context_overflow);
        }
    }

    #[test]
    fn structured_stream_retry_uses_provider_evidence() {
        use ProviderErrorKind::*;

        for (code, message, transient, kind, retryable) in [
            ("api_error", "", None, Unavailable, true),
            ("ThrottlingException", "", None, Unavailable, true),
            ("rate_limit_error", "", None, RateLimited, true),
            (
                "unknown_error",
                "Connection closed",
                Some(false),
                Rejected,
                false,
            ),
            (
                "insufficient_quota",
                "Connection closed",
                Some(true),
                Rejected,
                false,
            ),
            (
                "invalid_api_key",
                "Connection closed",
                None,
                Rejected,
                false,
            ),
            ("invalid_prompt", "Connection closed", None, Rejected, false),
            (
                "unknown_error",
                "Terminated by policy",
                None,
                Rejected,
                true,
            ),
        ] {
            let body = serde_json::json!({"error":{"type":code,"message":message}}).to_string();
            let error = CompletionError::from_provider_body(&body).with_transient(transient);
            let facts = error_facts(&error);
            assert_eq!((facts.kind, facts.retryable), (kind, retryable), "{body}");
        }
        let error = CompletionError::from_http_response(
            StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"server_error"}}"#,
        );
        assert_eq!(error_facts(&error).kind, Rejected);
    }

    #[test]
    fn transient_stream_errors_use_provider_evidence() {
        for (code, message) in [
            ("upstream_stream_read_error", "The stream failed"),
            ("upstream_request_failed", "The request failed"),
            ("upstream_connect_error", "The request failed"),
            (
                "websocket_connection_limit_reached",
                "The connection expired",
            ),
            (
                "",
                "upstream connect error or disconnect/reset before headers",
            ),
            ("", "HTTP/2 stream failed"),
            ("", "Anthropic stream ended before message_stop"),
            ("", "stream closed before response.completed"),
            ("", "Unable to forward upstream"),
            ("", "read ECONNRESET"),
            ("", "model is at capacity"),
            ("server_busy", "The request failed"),
            ("internal_server_error", "The request failed"),
            ("server_is_overloaded", "The request failed"),
            ("service_unavailable_error", "The request failed"),
            ("", "Please retry your request"),
        ] {
            let body = serde_json::json!({
                "type": "response.failed",
                "response": {"error": {"code": code, "message": message}}
            })
            .to_string();
            for error in [
                CompletionError::from_provider_body(&body),
                CompletionError::from_http_response(StatusCode::OK, &body),
            ] {
                let facts = error_facts(&error);
                assert_eq!(facts.kind, ProviderErrorKind::Unavailable, "{body}");
                assert!(facts.retryable, "{body}");
                assert_eq!(failure_reason(&error, &facts).as_deref(), Some(message));
            }
        }
    }

    #[test]
    fn gateway_diagnostic_redacts_endpoint() {
        let error = CompletionError::from_provider_body(
            r#"{"response":{"error":{"message":"request to https://fixture.invalid/?token=fixture-secret failed, reason: ECONNRESET"}}}"#,
        );
        let facts = error_facts(&error);
        assert_eq!(facts.kind, ProviderErrorKind::Unavailable);
        assert_eq!(
            failure_message(&error, &facts, "openai", None),
            "OpenAI error: request to [redacted] failed, reason: ECONNRESET"
        );
    }

    #[test]
    fn exhausted_plan_is_not_retried_as_http_throttling() {
        for code in [
            serde_json::json!(1308),
            serde_json::json!("1308"),
            serde_json::json!("insufficient_quota"),
        ] {
            let body =
                serde_json::json!({"error": {"code": code, "message": "Plan limit reached"}});
            let error = CompletionError::from_http_response(
                StatusCode::TOO_MANY_REQUESTS,
                body.to_string(),
            );
            let facts = error_facts(&error);
            assert_eq!(facts.kind, ProviderErrorKind::Rejected);
            assert_eq!(facts.status, Some(StatusCode::TOO_MANY_REQUESTS.as_u16()));
            assert!(!facts.retryable);
        }
    }

    #[tokio::test]
    async fn dns_failure_and_connection_refusal_have_distinct_details() {
        struct FailingResolver;
        impl reqwest::dns::Resolve for FailingResolver {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async {
                    Err(io::Error::other(
                        "fixture DNS failure: https://fixture.invalid/?token=fixture-secret",
                    )
                    .into())
                })
            }
        }

        let bound = tokio::net::TcpSocket::new_v4().unwrap();
        bound
            .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
            .unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(FailingResolver))
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        for (url, expected) in [
            (
                "http://fixture.invalid/?token=fixture-secret".into(),
                "fixture DNS failure: [redacted]",
            ),
            (
                format!(
                    "http://{}/?token=fixture-secret",
                    bound.local_addr().unwrap()
                ),
                "Connection refused (os error ",
            ),
        ] {
            let source = client.get(url).send().await.unwrap_err();
            let error =
                CompletionError::from_transport_error(rig::http_client::Error::transient(source));
            let facts = error_facts(&error);
            assert_eq!(facts.kind, ProviderErrorKind::Unavailable);
            let message = failure_message(&error, &facts, "openai", None);
            assert!(message.starts_with("Connection error: "), "{message}");
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("ECONNREFUSED"), "{message}");
            assert!(!message.contains("fixture-secret"));
        }
    }

    #[test]
    fn early_stream_end_uses_the_selected_api() {
        use super::super::ProviderApi;

        for error in [
            CompletionError::Truncated,
            CompletionError::from_transport_error(rig::http_client::Error::StreamEnded),
        ] {
            let facts = error_facts(&error);
            for (api, expected) in [
                (
                    ProviderApi::OpenAiResponses,
                    "OpenAI Responses stream ended before a terminal response event",
                ),
                (
                    ProviderApi::OpenAiCodexResponses,
                    "Codex stream ended without a stop reason",
                ),
            ] {
                assert_eq!(
                    failure_message(&error, &facts, "custom", Some(api)),
                    expected
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_preserves_os_error_without_synthesizing_code() {
        struct TimeoutResolver;
        impl reqwest::dns::Resolve for TimeoutResolver {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async { Err(io::Error::from_raw_os_error(libc::ETIMEDOUT).into()) })
            }
        }

        let source = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(TimeoutResolver))
            .build()
            .unwrap()
            .get("http://fixture.invalid")
            .send()
            .await
            .unwrap_err();
        let error =
            CompletionError::from_transport_error(rig::http_client::Error::transient(source));
        let original = io::Error::from_raw_os_error(libc::ETIMEDOUT);
        assert_eq!(
            failure_message(&error, &error_facts(&error), "openai", None),
            format!("Request timed out: {original}"),
        );
    }

    #[tokio::test]
    async fn disconnect_before_headers_has_safe_detail() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
        });
        let source = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("http://{address}/?token=fixture-secret"))
            .send()
            .await
            .unwrap_err();
        server.await.unwrap();
        let error =
            CompletionError::from_transport_error(rig::http_client::Error::transient(source));
        let facts = error_facts(&error);
        assert_eq!(facts.kind, ProviderErrorKind::Unavailable);
        assert_eq!(
            failure_message(&error, &facts, "openai", None),
            "Connection error: connection closed before message completed",
        );
    }

    #[test]
    fn retry_headers_use_milliseconds_then_seconds_then_date() {
        for (millis, seconds, expected) in [
            (Some("1500"), "309", Some(1500)),
            (Some("invalid"), "2.5", Some(2500)),
            (Some("-1"), "2", Some(2000)),
            (Some("NaN"), "2", Some(2000)),
            (Some("inf"), "2", Some(2000)),
            (None, "1000000000000000000", None),
            (None, "0", Some(0)),
            (None, "invalid", None),
            (None, "-1", None),
            (None, "Wed, 21 Oct 2015 07:28:00 GMT", None),
        ] {
            let mut headers = http::HeaderMap::new();
            headers.insert("retry-after", seconds.parse().unwrap());
            if let Some(millis) = millis {
                headers.insert("retry-after-ms", millis.parse().unwrap());
            }
            let error =
                CompletionError::from_http_response(StatusCode::SERVICE_UNAVAILABLE, "busy")
                    .with_response_headers(Some(headers));
            assert_eq!(
                error_facts(&error).retry_after,
                expected.map(std::time::Duration::from_millis)
            );
        }
        let date = chrono::Utc::now() + chrono::Duration::seconds(60);
        let error = CompletionError::from_provider_body(
            serde_json::json!({"error":{"headers":{"retry-after":date.to_rfc2822()}}}).to_string(),
        );
        let delay = error_facts(&error).retry_after.unwrap();
        assert!(delay > std::time::Duration::from_secs(58));
        assert!(delay <= std::time::Duration::from_secs(60));
    }

    #[test]
    fn provider_retry_hints_use_rig_without_overriding_invalid_headers() {
        for body in [
            r#"{"error":{"details":[{"retryDelay":"2.5s"}]}}"#,
            r#"{"error":{"message":"try again in 2.5s"}}"#,
        ] {
            let error = CompletionError::from_provider_body(body);
            assert_eq!(
                error_facts(&error).retry_after,
                Some(std::time::Duration::from_millis(2500))
            );
            let mut headers = http::HeaderMap::new();
            headers.insert("retry-after", "-1".parse().unwrap());
            assert_eq!(
                error_facts(&error.clone().with_response_headers(Some(headers))).retry_after,
                None
            );
            let mut headers = http::HeaderMap::new();
            headers.insert(
                "retry-after",
                http::HeaderValue::from_bytes(b"\xff").unwrap(),
            );
            assert_eq!(
                error_facts(&error.with_response_headers(Some(headers))).retry_after,
                None
            );
        }
    }

    #[test]
    fn ambiguous_errors_do_not_imply_transport_failure() {
        for (error, expected) in [
            (
                CompletionError::Provider("provider error".into()),
                ProviderErrorKind::Unknown,
            ),
            (
                CompletionError::Provider("Http client error: error decoding response body".into()),
                ProviderErrorKind::Unknown,
            ),
            (CompletionError::Truncated, ProviderErrorKind::Unavailable),
            (
                CompletionError::Response("invalid response".into()),
                ProviderErrorKind::InvalidResponse,
            ),
            (
                CompletionError::request(anyhow::anyhow!("invalid request")),
                ProviderErrorKind::InvalidRequest,
            ),
        ] {
            let facts = error_facts(&error);
            assert_eq!(facts.kind, expected);
            assert_eq!(facts.status, None);
            assert!(!facts.context_overflow);
        }
    }

    #[test]
    fn overflow_detection_requires_explicit_provider_evidence() {
        for (status, body, expected) in [
            (StatusCode::OK, "context_length_exceeded", true),
            (StatusCode::PAYLOAD_TOO_LARGE, "request_too_large", false),
            (StatusCode::BAD_REQUEST, "request_too_large", false),
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "image exceeds byte limit",
                false,
            ),
            (StatusCode::PAYLOAD_TOO_LARGE, "prompt too long", true),
            (StatusCode::BAD_REQUEST, "context_length_exceeded", true),
            (StatusCode::BAD_REQUEST, "prompt is too long", true),
            (
                StatusCode::BAD_REQUEST,
                "input token count exceeds the maximum",
                true,
            ),
            (StatusCode::BAD_REQUEST, "invalid input token count", false),
            (StatusCode::UNAUTHORIZED, "prompt is too long", false),
            (
                StatusCode::TOO_MANY_REQUESTS,
                "context_length_exceeded",
                false,
            ),
            (
                StatusCode::BAD_REQUEST,
                "rate limit: context_length_exceeded",
                false,
            ),
        ] {
            let error = CompletionError::from_http_response(status, body);
            assert_eq!(
                error_facts(&error).context_overflow,
                expected,
                "{status}: {body}"
            );
        }
        assert!(
            error_facts(&CompletionError::Response("context_length_exceeded".into()))
                .context_overflow
        );
        let typed = CompletionError::from_http_response(StatusCode::BAD_REQUEST, "input rejected")
            .with_provider_code(Some("context_length_exceeded".into()));
        assert!(error_facts(&typed).context_overflow);

        let refusal = CompletionError::ProviderResponse(
            rig::ProviderResponseError::without_status("prompt too long").with_refusal(true),
        );
        let facts = error_facts(&refusal);
        assert!(!facts.context_overflow);
        assert!(!facts.retryable);
    }
}
