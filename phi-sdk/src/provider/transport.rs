use bytes::Bytes;
use futures::StreamExt;
use rig::http_client::{self, HttpClientExt, LazyBody, MultipartForm, Request, Response};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod codex;

pub(super) use codex::{RejectionKind, codex_rejection, is_protocol_error, websocket_failure};

#[derive(Clone, Debug, Default)]
pub(crate) struct ProviderTransport {
    client: reqwest::Client,
    codex: Option<codex::CodexTransport>,
    http_retries: u32,
}

#[derive(Debug)]
struct ResponseBudget {
    remaining: usize,
    exceeded: bool,
    status: Option<u16>,
}

#[derive(Clone, Debug)]
pub(crate) struct ResponseScope(Option<Arc<Mutex<ResponseBudget>>>);

tokio::task_local! {
    static RESPONSE_SCOPE: ResponseScope;
}

impl ResponseScope {
    pub(crate) fn new(maximum: impl Into<Option<usize>>) -> Self {
        Self(maximum.into().map(|remaining| {
            Arc::new(Mutex::new(ResponseBudget {
                remaining,
                exceeded: false,
                status: None,
            }))
        }))
    }

    pub(crate) async fn run<F: std::future::Future>(&self, future: F) -> F::Output {
        RESPONSE_SCOPE.scope(self.clone(), future).await
    }

    pub(crate) fn exceeded_status(&self) -> Option<Option<u16>> {
        let budget = self.0.as_ref()?.lock().unwrap();
        budget.exceeded.then_some(budget.status)
    }

    fn record_status(&self, status: http::StatusCode) {
        if let Some(budget) = &self.0 {
            budget.lock().unwrap().status = Some(status.as_u16());
        }
    }

    fn charge(&self, bytes: usize) -> http_client::Result<()> {
        let Some(budget) = &self.0 else {
            return Ok(());
        };
        let mut budget = budget.lock().unwrap();
        if budget.exceeded || bytes > budget.remaining {
            budget.exceeded = true;
            return Err(http_client::Error::permanent(ResponseLimit));
        }
        budget.remaining -= bytes;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("provider response byte limit exceeded")]
struct ResponseLimit;

impl HttpClientExt for ProviderTransport {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let scope = RESPONSE_SCOPE.try_with(Clone::clone).ok();
        let transport = self.clone();
        async move {
            let Some(scope) = scope else {
                return http_client::ReqwestClient::from(transport.client)
                    .send(request)
                    .await;
            };
            let response = transport.bounded_response(request, scope).await?;
            let (parts, mut stream) = response.into_parts();
            let body: LazyBody = Box::pin(async move {
                let mut bytes = Vec::new();
                while let Some(chunk) = stream.next().await {
                    bytes.extend_from_slice(&chunk?);
                }
                Ok(Bytes::from(bytes))
            });
            Ok(Response::from_parts(parts, body))
        }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let scoped = RESPONSE_SCOPE.try_with(|_| ()).is_ok();
        let transport = http_client::ReqwestClient::from(self.client.clone());
        async move {
            if scoped {
                return Err(http_client::Error::StreamEnded);
            }
            transport.send_multipart(request).await
        }
    }

    fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<http_client::StreamingResponse>> + Send {
        let scope = RESPONSE_SCOPE.try_with(Clone::clone).ok();
        async move {
            if let Some(codex) = &self.codex {
                return codex.stream(self, request, scope).await;
            }
            self.http_stream(request, scope).await
        }
    }
}

impl ProviderTransport {
    pub(super) fn with_http_retries(mut self, max_retries: u32) -> Self {
        self.http_retries = max_retries;
        self
    }

    async fn http_stream(
        &self,
        request: Request<Bytes>,
        scope: Option<ResponseScope>,
    ) -> http_client::Result<http_client::StreamingResponse> {
        let send = |request| async {
            match scope.clone() {
                Some(scope) => self.bounded_response(request, scope).await,
                None => {
                    http_client::ReqwestClient::from(self.client.clone())
                        .send_streaming(request)
                        .await
                }
            }
        };
        for retry in 0..self.http_retries {
            let error = match send(request.clone()).await {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };
            let Some(delay) = self.http_retry_delay(&error, retry) else {
                return Err(error);
            };
            tokio::time::sleep(delay).await;
        }
        send(request).await
    }

    fn http_retry_delay(&self, error: &http_client::Error, retry: u32) -> Option<Duration> {
        use http::StatusCode;

        const MAX_DELAY: Duration = Duration::from_secs(60);
        let status = error.non_success_status()?;
        let retryable = if self.codex.is_some() {
            matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::INTERNAL_SERVER_ERROR
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            )
        } else {
            matches!(
                status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::CONFLICT | StatusCode::TOO_MANY_REQUESTS
            ) || status.is_server_error()
        };
        // Keep non-429 replays status-only; a 429 can also mean a terminal limit.
        let exhausted = status == StatusCode::TOO_MANY_REQUESTS
            && !super::error::error_facts(&rig::error::ProviderError::from_http_response(
                status,
                error.non_success_body().unwrap_or_default(),
            ))
            .retryable;
        if !retryable || exhausted {
            return None;
        }
        let headers = error.non_success_headers();
        let header = |name| headers?.get(name)?.to_str().ok();
        if let Some(delay) =
            super::error::parse_retry_headers(header("retry-after-ms"), header("retry-after"))
        {
            return (delay <= MAX_DELAY).then_some(delay);
        }
        Some(Duration::from_secs(1_u64.checked_shl(retry).unwrap_or(u64::MAX)).min(MAX_DELAY))
    }

    async fn bounded_response(
        &self,
        request: Request<Bytes>,
        scope: ResponseScope,
    ) -> http_client::Result<http_client::StreamingResponse> {
        scope.charge(0)?;
        let (parts, body) = request.into_parts();
        let response = self
            .client
            .request(parts.method, parts.uri.to_string())
            .headers(parts.headers)
            .body(body)
            .send()
            .await
            .map_err(http_client::Error::transient)?;
        let status = response.status();
        scope.record_status(status);
        let has_budget = scope.0.is_some();
        let mut builder = Response::builder()
            .status(status)
            .version(response.version());
        *builder.headers_mut().unwrap() = response.headers().clone();
        let stream =
            futures::stream::try_unfold((response, scope), |(mut response, scope)| async move {
                scope.charge(0)?;
                let chunk = response
                    .chunk()
                    .await
                    .map_err(http_client::Error::transient)?;
                match chunk {
                    Some(chunk) => {
                        scope.charge(chunk.len())?;
                        Ok(Some((chunk, (response, scope))))
                    }
                    None => Ok(None),
                }
            });
        let mut stream: http_client::BoxedStream = Box::pin(stream);
        if !status.is_success() {
            let headers = builder.headers_ref().unwrap().clone();
            const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
            let mut body = Some(Vec::new());
            // Continue counting after discarding the diagnostic only if there is a budget.
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if let Some(buffer) = &mut body {
                    if chunk.len() <= MAX_ERROR_BODY_BYTES - buffer.len() {
                        buffer.extend_from_slice(&chunk);
                    } else {
                        body = None;
                        if !has_budget {
                            break;
                        }
                    }
                }
            }
            let body = body
                .and_then(|body| String::from_utf8(body).ok())
                .unwrap_or_default();
            return Err(http_client::Error::non_success_with_details(
                status, headers, body,
            ));
        }
        builder.body(stream).map_err(http_client::Error::Protocol)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_retry_refuses_exhausted_plan_only_at_429() {
        use http::StatusCode;

        for (codex, status, body, replay) in [
            (
                true,
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"type":"insufficient_quota"}}"#,
                false,
            ),
            (true, StatusCode::TOO_MANY_REQUESTS, "", true),
            (
                true,
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":{"code":"usage_limit_reached"}}"#,
                true,
            ),
            (
                false,
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"insufficient_quota"}}"#,
                false,
            ),
            (false, StatusCode::CONFLICT, "", true),
        ] {
            let transport = if codex {
                ProviderTransport::codex()
            } else {
                ProviderTransport::default()
            }
            .with_http_retries(1);
            let error = http_client::Error::non_success_with_details(
                status,
                http::HeaderMap::new(),
                body.into(),
            );
            assert_eq!(
                transport.http_retry_delay(&error, 0).is_some(),
                replay,
                "{status} {body}"
            );
        }
    }
}
