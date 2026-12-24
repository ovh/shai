/// Blatant COPY / PASTE from openai_dive to add hooks for json manipulation
///
// Flexible chat client with JSON manipulation hooks
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use openai_dive::v1::{
    error::APIError,
    resources::chat::{
        ChatCompletionChunkResponse, ChatCompletionParameters, ChatCompletionResponse,
    },
};
use reqwest::{Method, RequestBuilder};
use reqwest_eventsource::{retry::Never, Event, EventSource, RequestBuilderExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::pin::Pin;
use std::time::Duration;

use crate::error::{retry_after_from_headers, RateLimitedError};

/// Error type for [`ChatClient`].
///
/// Wraps the upstream [`APIError`] while adding a [`RateLimitedError`] variant
/// that preserves the `Retry-After` hint, which `APIError` discards.
#[derive(Debug)]
pub enum ChatError {
    Api(APIError),
    RateLimited(RateLimitedError),
}

impl ChatError {
    /// Return the `Retry-After` delay if this error carries one.
    pub fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            ChatError::RateLimited(e) => e.retry_after,
            ChatError::Api(_) => None,
        }
    }
}

impl From<APIError> for ChatError {
    fn from(e: APIError) -> Self {
        ChatError::Api(e)
    }
}

impl fmt::Display for ChatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChatError::Api(e) => write!(f, "{}", e),
            ChatError::RateLimited(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for ChatError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ChatError::Api(e) => Some(e),
            ChatError::RateLimited(e) => Some(e),
        }
    }
}

/// Trait for JSON manipulation hooks
#[async_trait]
pub trait JsonHooks: Send + Sync {
    /// Called before sending JSON to the API
    async fn before_send(&self, json: Value) -> Result<Value, APIError> {
        Ok(json) // Default: no modification
    }

    /// Called after receiving JSON from the API (non-streaming)
    async fn after_receive(&self, json: Value) -> Result<Value, APIError> {
        Ok(json) // Default: no modification
    }

    /// Called after receiving JSON from the API (streaming chunks)
    async fn after_receive_stream(&self, json: Value) -> Result<Value, APIError> {
        // Default: use the same logic as after_receive
        self.after_receive(json).await
    }
}

/// Default implementation with no hooks
pub struct NoHooks;

#[async_trait]
impl JsonHooks for NoHooks {}

fn timeout_from_secs_str(value: Option<&str>, default: Duration) -> Duration {
    value
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(default)
}

/// Flexible chat client
#[derive(Clone, Debug)]
pub struct ChatClient {
    pub http_client: reqwest::Client,
    pub base_url: String,
    pub api_key: String,
    pub headers: Option<HashMap<String, String>>,
    pub organization: Option<String>,
    pub project: Option<String>,
}

impl ChatClient {
    /// Default time to wait for TCP/TLS connect (override: `SHAI_LLM_CONNECT_TIMEOUT_SECS`).
    pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
    /// Default idle time allowed between successive body reads; each successful read
    /// resets the timer (override: `SHAI_LLM_READ_TIMEOUT_SECS`).
    pub(crate) const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(300);

    /// Create a new chat client
    pub fn new(api_key: String, base_url: String) -> Self {
        Self {
            http_client: Self::build_http_client(),
            base_url,
            api_key,
            headers: None,
            organization: None,
            project: None,
        }
    }

    pub(crate) fn build_http_client_with(
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> reqwest::Client {
        reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(read_timeout)
            .build()
            .expect("failed to build HTTP client")
    }

    fn build_http_client() -> reqwest::Client {
        Self::build_http_client_with(
            Self::connect_timeout_from_env(),
            Self::read_timeout_from_env(),
        )
    }

    fn connect_timeout_from_env() -> Duration {
        Self::timeout_from_env(
            "SHAI_LLM_CONNECT_TIMEOUT_SECS",
            Self::DEFAULT_CONNECT_TIMEOUT,
        )
    }

    fn read_timeout_from_env() -> Duration {
        Self::timeout_from_env("SHAI_LLM_READ_TIMEOUT_SECS", Self::DEFAULT_READ_TIMEOUT)
    }

    fn timeout_from_env(var: &str, default: Duration) -> Duration {
        timeout_from_secs_str(std::env::var(var).ok().as_deref(), default)
    }

    /// Map a transport-layer failure to a [`ChatError`] that the retry layer can classify.
    pub(crate) fn chat_error_from_reqwest(error: reqwest::Error) -> ChatError {
        if error.is_timeout() || error.is_connect() {
            ChatError::Api(APIError::ServerError(format!("HTTP client error: {error}")))
        } else {
            ChatError::Api(APIError::ParseError(error.to_string()))
        }
    }

    fn api_error_from_eventsource(error: reqwest_eventsource::Error) -> APIError {
        match Self::chat_error_from_eventsource(error) {
            ChatError::Api(api_error) => api_error,
            ChatError::RateLimited(e) => APIError::StreamError(e.to_string()),
        }
    }

    fn chat_error_from_eventsource(error: reqwest_eventsource::Error) -> ChatError {
        match error {
            reqwest_eventsource::Error::Transport(err) => Self::chat_error_from_reqwest(err),
            other => ChatError::Api(APIError::StreamError(other.to_string())),
        }
    }

    /// Build a request with authentication headers
    fn build_request(&self, method: Method, path: &str, content_type: &str) -> RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        let mut request = self
            .http_client
            .request(method, &url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .bearer_auth(&self.api_key);

        if let Some(headers) = &self.headers {
            for (key, value) in headers {
                request = request.header(key, value);
            }
        }

        if let Some(organization) = &self.organization {
            request = request.header("OpenAI-Organization", organization);
        }

        if let Some(project) = &self.project {
            request = request.header("OpenAI-Project", project);
        }

        request
    }

    /// Map an HTTP status to the corresponding [`ChatError`].
    ///
    /// `retry_after` must be read from the response headers before the body
    /// is consumed.
    fn error_from_status(
        status: reqwest::StatusCode,
        retry_after: Option<std::time::Duration>,
        error_text: String,
    ) -> ChatError {
        match status.as_u16() {
            400 => ChatError::Api(APIError::InvalidRequestError(error_text)),
            401 => ChatError::Api(APIError::AuthenticationError(error_text)),
            403 => ChatError::Api(APIError::PermissionError(error_text)),
            404 => ChatError::Api(APIError::NotFoundError(error_text)),
            429 | 503 => ChatError::RateLimited(RateLimitedError::new(
                status.as_u16(),
                retry_after,
                error_text,
            )),
            _ => ChatError::Api(APIError::UnknownError(status.as_u16(), error_text)),
        }
    }

    /// Check status code and handle errors.
    ///
    /// Rate-limiting responses (429/503) are surfaced as [`ChatError::RateLimited`]
    /// so the caller can honor the `Retry-After` header. The header must be read
    /// before the body is consumed.
    async fn check_status_code(
        result: Result<reqwest::Response, reqwest::Error>,
    ) -> Result<reqwest::Response, ChatError> {
        match result {
            Ok(response) => {
                if response.status().is_success() {
                    Ok(response)
                } else {
                    let status = response.status();
                    let retry_after = retry_after_from_headers(response.headers());
                    let error_text = response.text().await.unwrap_or_default();
                    Err(Self::error_from_status(status, retry_after, error_text))
                }
            }
            Err(error) => Err(Self::chat_error_from_reqwest(error)),
        }
    }

    /// Chat completion with JSON hooks
    pub async fn chat_completion<H: JsonHooks>(
        &self,
        parameters: &ChatCompletionParameters,
        hooks: &H,
    ) -> Result<ChatCompletionResponse, ChatError> {
        // Serialize to JSON and apply before_send hook
        let mut json =
            serde_json::to_value(parameters).map_err(|e| APIError::ParseError(e.to_string()))?;
        json = hooks.before_send(json).await?;

        // Send request
        let result = self
            .build_request(Method::POST, "/chat/completions", "application/json")
            .json(&json)
            .send()
            .await;

        let response = Self::check_status_code(result).await?;

        // Get response text and apply after_receive hook
        let response_text = response
            .text()
            .await
            .map_err(Self::chat_error_from_reqwest)?;

        let mut response_json: Value = serde_json::from_str(&response_text)
            .map_err(|e| APIError::ParseError(e.to_string()))?;

        response_json = hooks.after_receive(response_json).await?;

        // Deserialize the modified JSON
        let completion_response: ChatCompletionResponse = serde_json::from_value(response_json)
            .map_err(|e| APIError::ParseError(e.to_string()))?;

        Ok(completion_response)
    }

    /// Chat completion streaming with JSON hooks
    pub async fn chat_completion_stream<H: JsonHooks + 'static>(
        &self,
        parameters: &ChatCompletionParameters,
        hooks: H,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<ChatCompletionChunkResponse, APIError>> + Send>>,
        ChatError,
    > {
        // Serialize to JSON and apply before_send hook
        let mut json =
            serde_json::to_value(parameters).map_err(|e| APIError::ParseError(e.to_string()))?;
        json = hooks.before_send(json).await?;

        // Create event source for streaming
        let mut event_source = self
            .build_request(Method::POST, "/chat/completions", "application/json")
            .json(&json)
            .eventsource()
            .map_err(|e| APIError::ParseError(e.to_string()))?;
        event_source.set_retry_policy(Box::new(Never));

        // Wait for the connection to be established before returning the
        // stream. A healthy connection emits `Event::Open` first; HTTP errors
        // (non-200 status, wrong content type) would otherwise only surface
        // as stream items, after the caller's retry loop has already accepted
        // the stream. Surfacing them here lets `LlmClient::chat_stream` retry
        // and honor `Retry-After` exactly like the non-streaming path.
        match event_source.next().await {
            Some(Ok(Event::Open)) => {}
            Some(Err(reqwest_eventsource::Error::InvalidStatusCode(status, response))) => {
                let retry_after = retry_after_from_headers(response.headers());
                let error_text = response.text().await.unwrap_or_default();
                return Err(Self::error_from_status(status, retry_after, error_text));
            }
            Some(Err(reqwest_eventsource::Error::InvalidContentType(content_type, response))) => {
                let error_text = response.text().await.unwrap_or_default();
                return Err(ChatError::Api(APIError::StreamError(format!(
                    "unexpected content-type {:?}: {}",
                    content_type, error_text
                ))));
            }
            Some(Err(e)) => return Err(Self::chat_error_from_eventsource(e)),
            Some(Ok(_)) => {
                return Err(ChatError::Api(APIError::StreamError(
                    "unexpected event before stream open".to_string(),
                )));
            }
            None => {
                return Err(ChatError::Api(APIError::StreamError(
                    "event stream closed before opening".to_string(),
                )));
            }
        }

        // Return stream that processes events
        let stream = async_stream::stream! {
            let mut event_source = event_source;
            while let Some(event) = event_source.next().await {
                match event {
                    Ok(Event::Open) => {}
                    Ok(Event::Message(message)) => {
                        if message.data == "[DONE]" {
                            break;
                        }

                        // Parse the event data
                        match serde_json::from_str::<Value>(&message.data) {
                            Ok(json) => {
                                // Apply after_receive_stream hook
                                match hooks.after_receive_stream(json).await {
                                    Ok(modified_json) => {
                                        // Deserialize the modified JSON
                                        match serde_json::from_value::<ChatCompletionChunkResponse>(modified_json) {
                                            Ok(chunk) => yield Ok(chunk),
                                            Err(e) => yield Err(APIError::ParseError(e.to_string())),
                                        }
                                    }
                                    Err(e) => yield Err(e),
                                }
                            }
                            Err(e) => yield Err(APIError::ParseError(e.to_string())),
                        }
                    }
                    Err(e) => {
                        yield Err(Self::api_error_from_eventsource(e));
                        break;
                    }
                }
            }
        };

        Ok(Box::pin(stream))
    }
}

// Note: types are already imported above, no need to re-export

#[cfg(test)]
mod tests {
    use super::*;
    use openai_dive::v1::resources::chat::{
        ChatCompletionParametersBuilder, ChatMessage, ChatMessageContent,
    };

    fn sample_params() -> ChatCompletionParameters {
        ChatCompletionParametersBuilder::default()
            .model("test-model".to_string())
            .messages(vec![ChatMessage::User {
                content: ChatMessageContent::Text("hello".into()),
                name: None,
            }])
            .build()
            .expect("valid chat parameters")
    }

    #[tokio::test]
    async fn rate_limit_surfaces_retry_after() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/chat/completions")
            .with_status(429)
            .with_header("retry-after", "2")
            .with_body(r#"{"error":"rate limited"}"#)
            .create_async()
            .await;

        let client = ChatClient::new("test-key".into(), server.url());
        let err = client
            .chat_completion(&sample_params(), &NoHooks)
            .await
            .expect_err("expected a rate-limit error");

        match err {
            ChatError::RateLimited(rate_limited) => {
                assert_eq!(rate_limited.status, 429);
                assert_eq!(
                    rate_limited.retry_after,
                    Some(std::time::Duration::from_secs(2))
                );
            }
            other => panic!("expected ChatError::RateLimited, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn service_unavailable_surfaces_retry_after() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/chat/completions")
            .with_status(503)
            .with_header("retry-after", "5")
            .with_body("unavailable")
            .create_async()
            .await;

        let client = ChatClient::new("test-key".into(), server.url());
        let err = client
            .chat_completion(&sample_params(), &NoHooks)
            .await
            .expect_err("expected a 503 error");

        assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn auth_error_stays_api_variant() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/chat/completions")
            .with_status(401)
            .with_body("unauthorized")
            .create_async()
            .await;

        let client = ChatClient::new("bad-key".into(), server.url());
        let err = client
            .chat_completion(&sample_params(), &NoHooks)
            .await
            .expect_err("expected an auth error");

        assert!(matches!(
            err,
            ChatError::Api(APIError::AuthenticationError(_))
        ));
        assert_eq!(err.retry_after(), None);
    }

    #[tokio::test]
    async fn stream_rate_limit_surfaces_retry_after() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/chat/completions")
            .with_status(429)
            .with_header("retry-after", "2")
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":"rate limited"}"#)
            .create_async()
            .await;

        let client = ChatClient::new("test-key".into(), server.url());
        let err = match client
            .chat_completion_stream(&sample_params(), NoHooks)
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("expected a rate-limit error before the stream is returned"),
        };

        match err {
            ChatError::RateLimited(rate_limited) => {
                assert_eq!(rate_limited.status, 429);
                assert_eq!(
                    rate_limited.retry_after,
                    Some(std::time::Duration::from_secs(2))
                );
            }
            other => panic!("expected ChatError::RateLimited, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn stream_auth_error_surfaces_before_stream() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/chat/completions")
            .with_status(401)
            .with_header("content-type", "application/json")
            .with_body("unauthorized")
            .create_async()
            .await;

        let client = ChatClient::new("bad-key".into(), server.url());
        let err = match client
            .chat_completion_stream(&sample_params(), NoHooks)
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("expected an auth error before the stream is returned"),
        };

        assert!(matches!(
            err,
            ChatError::Api(APIError::AuthenticationError(_))
        ));
    }

    #[tokio::test]
    async fn stream_success_yields_chunks() {
        let chunk_json = r#"{"id":"chatcmpl-test","object":"chat.completion.chunk","created":1700000000,"model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}"#;
        let body = format!("data: {}\n\ndata: [DONE]\n\n", chunk_json);

        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(body)
            .create_async()
            .await;

        let client = ChatClient::new("test-key".into(), server.url());
        let mut stream = client
            .chat_completion_stream(&sample_params(), NoHooks)
            .await
            .expect("stream should open on a 200 response");

        let mut chunks = Vec::new();
        while let Some(item) = stream.next().await {
            chunks.push(item.expect("chunk should parse"));
        }

        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].id.as_deref(), Some("chatcmpl-test"));
        assert_eq!(chunks[0].choices.len(), 1);
    }

    #[test]
    fn timeout_from_secs_str_uses_default_and_parses_override() {
        assert_eq!(
            timeout_from_secs_str(None, Duration::from_secs(10)),
            Duration::from_secs(10)
        );
        assert_eq!(
            timeout_from_secs_str(Some("45"), Duration::from_secs(10)),
            Duration::from_secs(45)
        );
        assert_eq!(
            timeout_from_secs_str(Some("nope"), Duration::from_secs(10)),
            Duration::from_secs(10)
        );
        assert_eq!(
            timeout_from_secs_str(Some("0"), Duration::from_secs(10)),
            Duration::from_secs(10)
        );
    }

    fn test_chat_client(base_url: String, connect: Duration, read: Duration) -> ChatClient {
        ChatClient {
            http_client: ChatClient::build_http_client_with(connect, read),
            base_url,
            api_key: "test-key".into(),
            headers: None,
            organization: None,
            project: None,
        }
    }

    #[tokio::test]
    async fn chat_completion_connect_failure_is_server_error() {
        // Raw listener: need a refused connection; mockito always accepts.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        drop(listener);

        let client = test_chat_client(
            format!("http://{addr}"),
            Duration::from_millis(500),
            Duration::from_millis(500),
        );
        let err = client
            .chat_completion(&sample_params(), &NoHooks)
            .await
            .expect_err("expected connect error");
        assert!(
            matches!(err, ChatError::Api(APIError::ServerError(_))),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn chat_completion_errors_when_response_body_stalls() {
        use tokio::io::AsyncWriteExt;

        // Raw socket: mockito cannot pause mid-chunked body past a read timeout.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let read_timeout = Duration::from_millis(120);
        let stall = Duration::from_millis(400);

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            drain_http_headers(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nchunk\r\n",
                )
                .await
                .expect("write first chunk");
            tokio::time::sleep(stall).await;
            let _ = socket.write_all(b"0\r\n\r\n").await;
        });

        let client = test_chat_client(
            format!("http://{addr}"),
            Duration::from_millis(500),
            read_timeout,
        );
        let err = client
            .chat_completion(&sample_params(), &NoHooks)
            .await
            .expect_err("expected read stall timeout");
        assert!(
            matches!(err, ChatError::Api(APIError::ServerError(_))),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn read_timeout_allows_active_trickle_past_idle_budget() {
        use tokio::io::AsyncWriteExt;

        // Raw socket: need timed gaps between chunk writes; mockito has no trickle API.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let gap = Duration::from_millis(40);
        let read_timeout = Duration::from_millis(150);
        let chunks = 6usize;

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            drain_http_headers(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .expect("write headers");
            for i in 0..chunks {
                let payload = format!("{i:05}");
                let chunk = format!("5\r\n{payload}\r\n");
                socket
                    .write_all(chunk.as_bytes())
                    .await
                    .expect("write chunk");
                tokio::time::sleep(gap).await;
            }
            socket.write_all(b"0\r\n\r\n").await.expect("write end");
        });

        let client = test_chat_client(
            format!("http://{addr}"),
            Duration::from_millis(500),
            read_timeout,
        );
        let response = client
            .http_client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("request should complete");
        let text = response.text().await.expect("body");
        assert_eq!(text.len(), chunks * 5);
    }

    #[tokio::test]
    async fn sse_stream_idle_stall_errors_without_reposting() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;

        // Raw socket: stalled SSE after the first event; mockito cannot hold the stream open.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let posts = Arc::new(AtomicUsize::new(0));
        let posts_in_server = posts.clone();
        let read_timeout = Duration::from_millis(120);
        const SSE_CHUNK: &[u8] = b"data: {\"id\":\"gen-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";

        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let posts = posts_in_server.clone();
                tokio::spawn(async move {
                    posts.fetch_add(1, Ordering::SeqCst);
                    let mut socket = socket;
                    drain_http_headers(&mut socket).await;
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n",
                        )
                        .await
                        .expect("write sse headers");
                    socket.write_all(SSE_CHUNK).await.expect("write sse event");
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });

        let client = test_chat_client(
            format!("http://{addr}"),
            Duration::from_millis(500),
            read_timeout,
        );

        let first_err = tokio::time::timeout(Duration::from_secs(2), async {
            let mut stream = client
                .chat_completion_stream(&sample_params(), NoHooks)
                .await
                .expect("stream opens");
            let mut first_err = None;
            let observe_until = tokio::time::Instant::now() + Duration::from_millis(900);
            while tokio::time::Instant::now() < observe_until {
                let remaining =
                    observe_until.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, stream.next()).await {
                    Ok(Some(Err(err))) if first_err.is_none() => first_err = Some(err),
                    Ok(Some(Err(_))) | Ok(Some(Ok(_))) => {}
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
            first_err.expect("expected a stream error before observe window ended")
        })
        .await
        .expect("stall should surface within bounded time");

        assert!(
            matches!(first_err, APIError::ServerError(_)),
            "{first_err:?}"
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1, "must not re-POST on stall");
    }

    async fn drain_http_headers(socket: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        loop {
            let n = socket.read(&mut chunk).await.expect("read request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
    }

    #[test]
    fn default_http_timeouts() {
        assert_eq!(ChatClient::DEFAULT_CONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(ChatClient::DEFAULT_READ_TIMEOUT, Duration::from_secs(300));
    }
}
