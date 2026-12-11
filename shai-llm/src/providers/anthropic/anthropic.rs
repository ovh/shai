use super::api::*;
use crate::chat::ChatClient;
use crate::error::{retry_after_from_headers, RateLimitedError};
use crate::provider::{EnvVar, LlmError, LlmProvider, LlmStream, ProviderInfo};
use async_trait::async_trait;
use futures::{stream, StreamExt};
use openai_dive::v1::resources::{
    chat::{
        ChatCompletionChoice, ChatCompletionChunkChoice, ChatCompletionChunkResponse,
        ChatCompletionParameters, ChatCompletionResponse, ChatMessage, ChatMessageContent,
        DeltaChatMessage, Function, ToolCall,
    },
    model::ListModelResponse,
    shared::{FinishReason, Usage},
};
use reqwest::Client;
use serde_json::json;

pub struct AnthropicProvider {
    api_key: String,
    client: Client,
    base_url: String,
}

impl AnthropicProvider {
    pub fn new(api_key: String) -> Self {
        Self {
            api_key,
            client: Client::new(),
            base_url: ANTHROPIC_API_BASE.to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(api_key: String, base_url: String) -> Self {
        Self {
            api_key,
            client: Client::new(),
            base_url,
        }
    }

    /// Create Anthropic provider from environment variables
    /// Returns None if required environment variables are not set
    pub fn from_env() -> Option<Self> {
        std::env::var("ANTHROPIC_API_KEY").ok().map(Self::new)
    }

    /// Build an error for a failed Anthropic HTTP response.
    ///
    /// Rate-limiting statuses (429, 503, 529) are surfaced as [`RateLimitedError`]
    /// so the retry logic can honor the `Retry-After` header.
    fn http_error(
        status: reqwest::StatusCode,
        headers: &reqwest::header::HeaderMap,
        body: String,
    ) -> LlmError {
        match status.as_u16() {
            429 | 503 | 529 => Box::new(RateLimitedError::new(
                status.as_u16(),
                retry_after_from_headers(headers),
                format!("Anthropic API error: {}", body),
            )),
            _ => Box::new(ChatClient::error_from_status(
                status,
                None,
                format!("Anthropic API error (HTTP {}): {}", status.as_u16(), body),
            )),
        }
    }

    async fn parse_anthropic_stream(response: reqwest::Response) -> Result<LlmStream, LlmError> {
        let stream = response.bytes_stream();

        let parsed_stream = stream
            .map(|chunk_result| match chunk_result {
                Ok(chunk) => {
                    let chunk_str = String::from_utf8_lossy(&chunk);
                    Self::parse_sse_chunk(&chunk_str)
                }
                Err(e) => vec![Err(Box::new(e) as LlmError)],
            })
            .flat_map(stream::iter);

        Ok(Box::new(Box::pin(parsed_stream)))
    }

    fn parse_sse_chunk(chunk: &str) -> Vec<Result<ChatCompletionChunkResponse, LlmError>> {
        let mut results = Vec::new();
        let mut current_event_type: Option<String> = None;
        let mut current_data = String::new();

        for line in chunk.lines() {
            let line = line.trim();

            if let Some(event_type) = line.strip_prefix("event: ") {
                current_event_type = Some(event_type.to_string());
            } else if let Some(data) = line.strip_prefix("data: ") {
                current_data = data.to_string();
            } else if line.is_empty() && current_event_type.is_some() {
                // End of SSE event
                if let Some(event_type) = current_event_type.take() {
                    match Self::process_anthropic_event(&event_type, &current_data) {
                        Ok(Some(response)) => results.push(Ok(response)),
                        Ok(None) => {} // Non-content events like ping
                        Err(e) => results.push(Err(e)),
                    }
                    current_data.clear();
                }
            }
        }

        results
    }

    fn process_anthropic_event(
        event_type: &str,
        data: &str,
    ) -> Result<Option<ChatCompletionChunkResponse>, LlmError> {
        match serde_json::from_str::<AnthropicStreamEvent>(data) {
            Ok(event) => Self::convert_anthropic_event_to_stream_response(event),
            Err(e) => {
                // Don't fail on unknown events, just skip them
                if event_type == "ping" {
                    Ok(None)
                } else {
                    Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "Failed to parse Anthropic event {}: {}. Error: {}",
                            event_type, data, e
                        ),
                    )) as LlmError)
                }
            }
        }
    }

    fn convert_anthropic_event_to_stream_response(
        event: AnthropicStreamEvent,
    ) -> Result<Option<ChatCompletionChunkResponse>, LlmError> {
        match event {
            AnthropicStreamEvent::ContentBlockDelta { delta, .. } => {
                let content = match delta {
                    AnthropicDelta::TextDelta { text } => Some(ChatMessageContent::Text(text)),
                    AnthropicDelta::ThinkingDelta { thinking: _ } => return Ok(None), // Skip thinking content
                    AnthropicDelta::InputJsonDelta { partial_json } => {
                        Some(ChatMessageContent::Text(partial_json))
                    }
                };

                Ok(Some(ChatCompletionChunkResponse {
                    id: Some(format!("anthropic-{}", uuid::Uuid::new_v4())),
                    object: "chat.completion.chunk".to_string(),
                    created: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs() as u32,
                    model: "claude".to_string(),
                    choices: vec![ChatCompletionChunkChoice {
                        index: Some(0),
                        delta: DeltaChatMessage::Assistant {
                            content,
                            reasoning: None,
                            reasoning_content: None,
                            refusal: None,
                            name: None,
                            tool_calls: None,
                        },
                        finish_reason: None,
                        logprobs: None,
                    }],
                    usage: None,
                    system_fingerprint: None,
                }))
            }
            AnthropicStreamEvent::MessageDelta { delta, .. } => {
                let finish_reason = delta.stop_reason.map(|_| FinishReason::StopSequenceReached);

                Ok(Some(ChatCompletionChunkResponse {
                    id: Some(format!("anthropic-{}", uuid::Uuid::new_v4())),
                    object: "chat.completion.chunk".to_string(),
                    created: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs() as u32,
                    model: "claude".to_string(),
                    choices: vec![ChatCompletionChunkChoice {
                        index: Some(0),
                        delta: DeltaChatMessage::Assistant {
                            content: None,
                            reasoning: None,
                            reasoning_content: None,
                            refusal: None,
                            name: None,
                            tool_calls: None,
                        },
                        finish_reason,
                        logprobs: None,
                    }],
                    usage: None,
                    system_fingerprint: None,
                }))
            }
            AnthropicStreamEvent::MessageStop => Ok(Some(ChatCompletionChunkResponse {
                id: Some(format!("anthropic-{}", uuid::Uuid::new_v4())),
                object: "chat.completion.chunk".to_string(),
                created: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as u32,
                model: "claude".to_string(),
                choices: vec![ChatCompletionChunkChoice {
                    index: Some(0),
                    delta: DeltaChatMessage::Assistant {
                        content: None,
                        reasoning: None,
                        reasoning_content: None,
                        refusal: None,
                        name: None,
                        tool_calls: None,
                    },
                    finish_reason: Some(FinishReason::StopSequenceReached),
                    logprobs: None,
                }],
                usage: None,
                system_fingerprint: None,
            })),
            _ => Ok(None), // Skip other events like message_start, content_block_start, ping, etc.
        }
    }

    pub(crate) fn convert_to_anthropic_format(
        &self,
        request: &ChatCompletionParameters,
    ) -> serde_json::Value {
        let (system_messages, messages) = self.convert_messages(&request.messages);

        let mut anthropic_request = json!({
            "model": request.model,
            "max_tokens": request.max_tokens.unwrap_or(1000),
            "messages": messages
        });

        if !system_messages.is_empty() {
            anthropic_request["system"] = json!(system_messages.join("\n\n"));
        }

        if let Some(tools) = &request.tools {
            anthropic_request["tools"] = json!(self.convert_tools(tools));
        }

        anthropic_request
    }

    fn convert_messages(&self, messages: &[ChatMessage]) -> (Vec<String>, Vec<serde_json::Value>) {
        let mut system_messages = Vec::new();
        let mut converted_messages = Vec::new();

        for (i, msg) in messages.iter().enumerate() {
            match msg {
                ChatMessage::System { content, .. } => {
                    system_messages.push(self.extract_content_text(content));
                }
                ChatMessage::User { content, .. } => {
                    converted_messages.push(json!({
                        "role": "user",
                        "content": self.extract_content_text(content)
                    }));
                }
                ChatMessage::Assistant {
                    content,
                    tool_calls,
                    ..
                } => {
                    let is_final = i == messages.len() - 1;
                    if let Some(assistant_content) =
                        self.build_assistant_content(content, tool_calls, is_final)
                    {
                        converted_messages.push(json!({
                            "role": "assistant",
                            "content": assistant_content
                        }));
                    }
                }
                ChatMessage::Developer { content, .. } => {
                    converted_messages.push(json!({
                        "role": "user",
                        "content": self.extract_content_text(content)
                    }));
                }
                ChatMessage::Tool {
                    content,
                    tool_call_id,
                    ..
                } => {
                    converted_messages.push(json!({
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": tool_call_id,
                            "content": content.clone()
                        }]
                    }));
                }
            }
        }

        (system_messages, converted_messages)
    }

    fn build_assistant_content(
        &self,
        content: &Option<ChatMessageContent>,
        tool_calls: &Option<Vec<ToolCall>>,
        is_final: bool,
    ) -> Option<serde_json::Value> {
        match tool_calls {
            Some(calls) => {
                let mut blocks = Vec::new();

                // Add text content if present
                if let Some(text_content) = content {
                    let text = self.extract_content_text(text_content);
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }

                // Add tool_use blocks
                for call in calls {
                    let input = serde_json::from_str(&call.function.arguments)
                        .unwrap_or_else(|_| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.function.name,
                        "input": input
                    }));
                }

                Some(json!(blocks))
            }
            None => {
                let text = content
                    .as_ref()
                    .map(|c| self.extract_content_text(c))
                    .unwrap_or_default();

                // Only allow empty content if this is the final assistant message
                if text.is_empty() && !is_final {
                    None // Skip this empty assistant message
                } else {
                    Some(json!(text))
                }
            }
        }
    }

    fn convert_tools(
        &self,
        tools: &[openai_dive::v1::resources::chat::ChatCompletionTool],
    ) -> Vec<serde_json::Value> {
        tools.iter().map(|tool| {
            json!({
                "name": tool.function.name,
                "description": tool.function.description.as_ref().unwrap_or(&tool.function.name),
                "input_schema": tool.function.parameters
            })
        }).collect()
    }

    fn extract_content_text(&self, content: &ChatMessageContent) -> String {
        match content {
            ChatMessageContent::Text(text) => text.clone(),
            ChatMessageContent::ContentPart(parts) => {
                parts
                    .iter()
                    .filter_map(|part| {
                        match part {
                            openai_dive::v1::resources::chat::ChatMessageContentPart::Text(
                                text_part,
                            ) => Some(text_part.text.clone()),
                            _ => None, // Skip images, audio, etc.
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            ChatMessageContent::None => String::new(),
        }
    }

    fn convert_from_anthropic_format(
        &self,
        response: serde_json::Value,
    ) -> Result<ChatCompletionResponse, LlmError> {
        let mut text_content = Vec::new();
        let mut tool_calls = Vec::new();

        // Parse content array
        if let Some(content_array) = response["content"].as_array() {
            for content_block in content_array {
                match content_block["type"].as_str() {
                    Some("text") => {
                        if let Some(text) = content_block["text"].as_str() {
                            text_content.push(text.to_string());
                        }
                    }
                    Some("tool_use") => {
                        if let (Some(id), Some(name), Some(input)) = (
                            content_block["id"].as_str(),
                            content_block["name"].as_str(),
                            content_block["input"].as_object(),
                        ) {
                            tool_calls.push(ToolCall {
                                id: id.to_string(),
                                r#type: "function".to_string(),
                                function: Function {
                                    name: name.to_string(),
                                    arguments: serde_json::to_string(input).unwrap_or_default(),
                                },
                            });
                        }
                    }
                    _ => {} // Skip other content types
                }
            }
        }

        // Combine text content
        let combined_text = text_content.join(" ").trim().to_string();
        let content = if combined_text.is_empty() {
            None
        } else {
            Some(ChatMessageContent::Text(combined_text))
        };

        // Convert tool_calls to Option
        let tool_calls_option = if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        };

        Ok(ChatCompletionResponse {
            id: Some(response["id"].as_str().unwrap_or("").to_string()),
            object: "chat.completion".to_string(),
            created: 0,
            model: response["model"].as_str().unwrap_or("").to_string(),
            choices: vec![ChatCompletionChoice {
                index: 0,
                message: ChatMessage::Assistant {
                    content,
                    reasoning: None,
                    reasoning_content: None,
                    refusal: None,
                    name: None,
                    audio: None,
                    tool_calls: tool_calls_option,
                },
                finish_reason: Some(FinishReason::StopSequenceReached),
                logprobs: None,
            }],
            usage: Some(Usage {
                prompt_tokens: Some(response["usage"]["input_tokens"].as_u64().unwrap_or(0) as u32),
                completion_tokens: Some(
                    response["usage"]["output_tokens"].as_u64().unwrap_or(0) as u32
                ),
                total_tokens: response["usage"]["input_tokens"].as_u64().unwrap_or(0) as u32
                    + response["usage"]["output_tokens"].as_u64().unwrap_or(0) as u32,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            }),
            service_tier: None,
            system_fingerprint: None,
        })
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn models(&self) -> Result<ListModelResponse, LlmError> {
        // Anthropic doesn't have a models endpoint, so we return a hardcoded list
        use openai_dive::v1::resources::model::Model;

        let models = vec![
            Model {
                id: "claude-3-5-sonnet-20241022".to_string(),
                object: "model".to_string(),
                created: Some(1640995200), // Dummy timestamp
                owned_by: "anthropic".to_string(),
            },
            Model {
                id: "claude-3-5-haiku-20241022".to_string(),
                object: "model".to_string(),
                created: Some(1640995200),
                owned_by: "anthropic".to_string(),
            },
            Model {
                id: "claude-3-opus-20240229".to_string(),
                object: "model".to_string(),
                created: Some(1640995200),
                owned_by: "anthropic".to_string(),
            },
            Model {
                id: "claude-3-sonnet-20240229".to_string(),
                object: "model".to_string(),
                created: Some(1640995200),
                owned_by: "anthropic".to_string(),
            },
            Model {
                id: "claude-3-haiku-20240307".to_string(),
                object: "model".to_string(),
                created: Some(1640995200),
                owned_by: "anthropic".to_string(),
            },
        ];

        Ok(ListModelResponse {
            object: "list".to_string(),
            data: models,
        })
    }

    async fn chat(
        &self,
        request: ChatCompletionParameters,
    ) -> Result<ChatCompletionResponse, LlmError> {
        let anthropic_request = self.convert_to_anthropic_format(&request);

        let response = self
            .client
            .post(format!("{}/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("Content-Type", "application/json")
            .json(&anthropic_request)
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let headers = response.headers().clone();
            let error_text = response.text().await?;
            return Err(Self::http_error(status, &headers, error_text));
        }

        let anthropic_response: serde_json::Value = response.json().await?;
        self.convert_from_anthropic_format(anthropic_response)
    }

    async fn chat_stream(&self, request: ChatCompletionParameters) -> Result<LlmStream, LlmError> {
        let mut anthropic_request = self.convert_to_anthropic_format(&request);
        // Add streaming parameter
        anthropic_request["stream"] = json!(true);

        let response = self
            .client
            .post(format!("{}/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("Content-Type", "application/json")
            .json(&anthropic_request)
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let headers = response.headers().clone();
            let error_text = response.text().await?;
            return Err(Self::http_error(status, &headers, error_text));
        }

        Self::parse_anthropic_stream(response).await
    }

    fn supports_functions(&self, model: String) -> bool {
        true // Anthropic supports function calling via tool use
    }

    fn supports_structured_output(&self, model: String) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        "anthropic"
    }

    fn info() -> ProviderInfo {
        ProviderInfo {
            name: "anthropic",
            display_name: "Anthropic (Claude 3.5 Sonnet, Claude 3 Opus)",
            env_vars: vec![EnvVar::required("ANTHROPIC_API_KEY", "Anthropic API key")],
        }
    }
}

#[cfg(test)]
mod http_error_tests {
    use super::AnthropicProvider;
    use crate::chat::ChatError;
    use crate::error::RateLimitedError;
    use openai_dive::v1::error::APIError;
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    use reqwest::StatusCode;
    use std::time::Duration;

    fn headers_with_retry_after(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn rate_limited_statuses_carry_retry_after() {
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::from_u16(529).unwrap(),
        ] {
            let headers = headers_with_retry_after("3");
            let error = AnthropicProvider::http_error(status, &headers, "overloaded".into());
            let rate_limited = error
                .downcast_ref::<RateLimitedError>()
                .expect("expected RateLimitedError");
            assert_eq!(rate_limited.status, status.as_u16());
            assert_eq!(rate_limited.retry_after, Some(Duration::from_secs(3)));
            assert!(rate_limited.message.contains("overloaded"));
        }
    }

    #[test]
    fn permanent_http_errors_use_typed_api_errors() {
        let headers = headers_with_retry_after("3");
        for (status, expected) in [
            (
                StatusCode::BAD_REQUEST,
                APIError::InvalidRequestError(String::new()),
            ),
            (
                StatusCode::UNAUTHORIZED,
                APIError::AuthenticationError(String::new()),
            ),
            (
                StatusCode::FORBIDDEN,
                APIError::PermissionError(String::new()),
            ),
            (
                StatusCode::NOT_FOUND,
                APIError::NotFoundError(String::new()),
            ),
        ] {
            let error = AnthropicProvider::http_error(status, &headers, "provider error".into());
            let Some(ChatError::Api(actual)) = error.downcast_ref::<ChatError>() else {
                panic!("expected typed API error for {status}: {error}");
            };
            assert_eq!(
                std::mem::discriminant(actual),
                std::mem::discriminant(&expected)
            );
            assert!(error.to_string().contains(&status.as_u16().to_string()));
            assert!(error.to_string().contains("provider error"));
        }
    }

    #[test]
    fn other_server_errors_preserve_status_and_body() {
        let error = AnthropicProvider::http_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &HeaderMap::new(),
            "server error".into(),
        );
        assert!(matches!(
            error.downcast_ref::<ChatError>(),
            Some(ChatError::Api(APIError::UnknownError(500, _)))
        ));
        assert!(error.to_string().contains("500"));
        assert!(error.to_string().contains("server error"));
    }
}
