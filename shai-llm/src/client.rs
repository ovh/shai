use crate::tool::ToolBox;
use crate::ToolCallMethod;

// llm/client.rs
use super::provider::{LlmError, LlmProvider, LlmStream, ProviderInfo};
use super::providers::{
    anthropic::AnthropicProvider, mistral::MistralProvider, ollama::OllamaProvider,
    openai::OpenAIProvider, openai_compatible::OpenAICompatibleProvider,
    openrouter::OpenRouterProvider, ovhcloud::OvhCloudProvider,
};
use openai_dive::v1::resources::chat::ChatCompletionParametersBuilder;
use openai_dive::v1::resources::{
    chat::{ChatCompletionParameters, ChatCompletionResponse, ChatMessage, ChatMessageContent},
    model::ListModelResponse,
};
use regex::Regex;
use std::sync::LazyLock;
use tracing::warn;

static THINK_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<think>(.*?)</think>").unwrap());

#[derive(Debug)]
pub struct LlmClient {
    provider: Box<dyn LlmProvider>,
}

/// Provider Factory related method
impl LlmClient {
    /// Create an OpenAI provider from environment variables
    /// Returns None if required environment variables are not set
    pub fn from_env_openai() -> Option<Self> {
        OpenAIProvider::from_env().map(|provider| Self {
            provider: Box::new(provider),
        })
    }

    /// Create an Anthropic provider from environment variables
    /// Returns None if required environment variables are not set
    pub fn from_env_anthropic() -> Option<Self> {
        AnthropicProvider::from_env().map(|provider| Self {
            provider: Box::new(provider),
        })
    }

    /// Create an Ollama provider from environment variables
    /// Always returns Some since Ollama has a default base URL
    pub fn from_env_ollama() -> Option<Self> {
        OllamaProvider::from_env().map(|provider| Self {
            provider: Box::new(provider),
        })
    }

    /// Create an OpenRouter provider from environment variables
    /// Returns None if required environment variables are not set
    pub fn from_env_openrouter() -> Option<Self> {
        OpenRouterProvider::from_env().map(|provider| Self {
            provider: Box::new(provider),
        })
    }

    /// Create an OpenAI Compatible provider from environment variables
    /// Returns None if required environment variables are not set
    pub fn from_env_openai_compatible() -> Option<Self> {
        OpenAICompatibleProvider::from_env().map(|provider| Self {
            provider: Box::new(provider),
        })
    }

    /// Create an OVH Cloud provider from environment variables
    /// Returns None if required environment variables are not set
    pub fn from_env_ovhcloud() -> Option<Self> {
        OvhCloudProvider::from_env().map(|provider| Self {
            provider: Box::new(provider),
        })
    }

    /// Create a Mistral provider from environment variables
    /// Returns None if required environment variables are not set
    pub fn from_env_mistral() -> Option<Self> {
        MistralProvider::from_env().map(|provider| Self {
            provider: Box::new(provider),
        })
    }

    pub fn openai(api_key: String) -> Self {
        Self {
            provider: Box::new(OpenAIProvider::new(api_key)),
        }
    }

    pub fn compatible(api_key: String, base_url: String) -> Self {
        Self {
            provider: Box::new(OpenAICompatibleProvider::new(api_key, base_url)),
        }
    }

    pub fn openrouter(api_key: String) -> Self {
        Self {
            provider: Box::new(OpenRouterProvider::new(api_key)),
        }
    }

    pub fn ovhcloud(api_key: String, base_url: Option<String>) -> Self {
        Self {
            provider: Box::new(OvhCloudProvider::new(api_key, base_url)),
        }
    }

    pub fn anthropic(api_key: String) -> Self {
        Self {
            provider: Box::new(AnthropicProvider::new(api_key)),
        }
    }

    pub fn ollama(base_url: String) -> Self {
        Self {
            provider: Box::new(OllamaProvider::new(Some(base_url))),
        }
    }

    /// Ollama with an optional API key, sent as a Bearer token.
    pub fn ollama_with_key(base_url: String, api_key: Option<String>) -> Self {
        Self {
            provider: Box::new(OllamaProvider::with_api_key(Some(base_url), api_key)),
        }
    }

    pub fn mistral(api_key: String) -> Self {
        Self {
            provider: Box::new(MistralProvider::new(api_key)),
        }
    }

    /// Get all available LLM clients from environment variables
    /// Returns clients in order of preference for testing
    pub fn first_from_env() -> Option<Self> {
        if let Ok(provider) = std::env::var("SHAI_PROVIDER") {
            match provider.as_str() {
                "ovhcloud" => return Self::from_env_ovhcloud(),
                "openai" => return Self::from_env_openai(),
                "mistral" => return Self::from_env_mistral(),
                "anthropic" => return Self::from_env_anthropic(),
                "openrouter" => return Self::from_env_openrouter(),
                "openai_compatible" => return Self::from_env_openai_compatible(),
                "ollama" => return Self::from_env_ollama(),
                _ => {} // Fall through to default behavior
            }
        }

        if let Some(client) = Self::from_env_ovhcloud() {
            return Some(client);
        }
        if let Some(client) = Self::from_env_openai() {
            return Some(client);
        }
        if let Some(client) = Self::from_env_mistral() {
            return Some(client);
        }
        if let Some(client) = Self::from_env_anthropic() {
            return Some(client);
        }
        if let Some(client) = Self::from_env_openrouter() {
            return Some(client);
        }
        if let Some(client) = Self::from_env_openai_compatible() {
            return Some(client);
        }
        if let Some(client) = Self::from_env_ollama() {
            return Some(client);
        }
        None
    }

    /// Get information about all available providers
    pub fn list_providers() -> Vec<ProviderInfo> {
        vec![
            OvhCloudProvider::info(),
            MistralProvider::info(),
            OllamaProvider::info(),
            OpenAICompatibleProvider::info(),
            OpenRouterProvider::info(),
            AnthropicProvider::info(),
            OpenAIProvider::info(),
        ]
    }

    /// Helper function to get a value from config or fall back to environment variable
    fn get_or_env(
        env_values: &std::collections::HashMap<String, String>,
        key: &str,
    ) -> Option<String> {
        env_values
            .get(key)
            .cloned()
            .or_else(|| std::env::var(key).ok())
    }

    /// Create a provider dynamically based on name and environment values
    /// Falls back to actual environment variables if not found in config
    pub fn create_provider(
        provider_name: &str,
        env_values: &std::collections::HashMap<String, String>,
    ) -> Result<Self, LlmError> {
        match provider_name {
            "openai" => {
                let api_key = Self::get_or_env(env_values, "OPENAI_API_KEY")
                    .ok_or("OPENAI_API_KEY not found in config or environment")?;
                Ok(Self::openai(api_key))
            }
            "anthropic" => {
                let api_key = Self::get_or_env(env_values, "ANTHROPIC_API_KEY")
                    .ok_or("ANTHROPIC_API_KEY not found in config or environment")?;
                Ok(Self::anthropic(api_key))
            }
            "ollama" => {
                let base_url = Self::get_or_env(env_values, "OLLAMA_BASE_URL")
                    .unwrap_or_else(|| "http://localhost:11434/v1".to_string());
                let api_key = Self::get_or_env(env_values, "OLLAMA_API_KEY");
                Ok(Self::ollama_with_key(base_url, api_key))
            }
            "mistral" => {
                let api_key = Self::get_or_env(env_values, "MISTRAL_API_KEY")
                    .ok_or("MISTRAL_API_KEY not found in config or environment")?;
                Ok(Self::mistral(api_key))
            }
            "ovhcloud" => {
                let api_key = Self::get_or_env(env_values, "OVH_API_KEY").unwrap_or_default();
                let base_url = Self::get_or_env(env_values, "OVH_BASE_URL");
                Ok(Self::ovhcloud(api_key, base_url))
            }
            "openrouter" => {
                let api_key = Self::get_or_env(env_values, "OPENROUTER_API_KEY")
                    .ok_or("OPENROUTER_API_KEY not found in config or environment")?;
                Ok(Self::openrouter(api_key))
            }
            "openai_compatible" => {
                let api_key = Self::get_or_env(env_values, "OPENAI_COMPATIBLE_API_KEY")
                    .ok_or("OPENAI_COMPATIBLE_API_KEY not found in config or environment")?;
                let base_url = Self::get_or_env(env_values, "OPENAI_COMPATIBLE_BASE_URL")
                    .ok_or("OPENAI_COMPATIBLE_BASE_URL not found in config or environment")?;
                Ok(Self::compatible(api_key, base_url))
            }
            _ => Err(format!("Unknown provider: {}", provider_name).into()),
        }
    }
}

/// Provider Delegate
impl LlmClient {
    pub async fn models(&self) -> Result<ListModelResponse, LlmError> {
        self.provider.models().await
    }

    pub async fn default_model(&self) -> Result<String, LlmError> {
        if let Ok(model) = std::env::var("SHAI_MODEL") {
            Ok(model)
        } else {
            self.provider.default_model().await
        }
    }

    pub fn provider_name(&self) -> &'static str {
        self.provider.name()
    }

    /// Get a reference to the underlying provider (for testing)
    pub fn provider(&self) -> &dyn LlmProvider {
        &*self.provider
    }
}

/// Higher level chat client
impl LlmClient {
    /// Default maximum number of retry attempts for transient errors.
    const DEFAULT_MAX_RETRIES: usize = 3;
    /// Base delay in milliseconds for exponential backoff.
    const RETRY_BASE_DELAY_MS: u64 = 1000;
    /// Cap for a server-announced `Retry-After` delay (5 minutes).
    const MAX_RETRY_AFTER_MS: u64 = 300_000;

    /// Returns true if the error is likely transient and worth retrying.
    ///
    /// Client errors that won't fix themselves by retrying (bad request,
    /// authentication, permission, not found) are not retried. Everything else
    /// (rate limits, server errors, network issues) is.
    fn is_retryable_error(error: &LlmError) -> bool {
        use openai_dive::v1::error::APIError;

        // 429/503/529 are transient by nature
        if error
            .downcast_ref::<crate::error::RateLimitedError>()
            .is_some()
        {
            return true;
        }

        if let Some(chat_error) = error.downcast_ref::<crate::chat::ChatError>() {
            match chat_error {
                crate::chat::ChatError::RateLimited(_) => return true,
                crate::chat::ChatError::Api(api_error) => {
                    return Self::is_retryable_api_error(api_error)
                }
            }
        }

        match error.downcast_ref::<APIError>() {
            Some(api_error) => Self::is_retryable_api_error(api_error),
            // Network errors, unexpected failures, etc: retry
            None => true,
        }
    }

    fn is_retryable_api_error(error: &openai_dive::v1::error::APIError) -> bool {
        use openai_dive::v1::error::APIError;
        match error {
            APIError::InvalidRequestError(_)
            | APIError::AuthenticationError(_)
            | APIError::PermissionError(_)
            | APIError::NotFoundError(_) => false,
            APIError::UnknownError(status, _) => !matches!(status, 400 | 401 | 403 | 404),
            _ => true,
        }
    }

    /// Extract a `Retry-After` delay announced by the server, if any.
    fn retry_after_from_error(error: &LlmError) -> Option<std::time::Duration> {
        if let Some(rate_limited) = error.downcast_ref::<crate::error::RateLimitedError>() {
            return rate_limited.retry_after;
        }
        if let Some(chat_error) = error.downcast_ref::<crate::chat::ChatError>() {
            return chat_error.retry_after();
        }
        None
    }

    /// Compute the delay before the next retry attempt.
    ///
    /// Honors the server-announced `Retry-After` delay (capped at
    /// [`MAX_RETRY_AFTER_MS`]) when present, otherwise falls back to
    /// exponential backoff.
    fn retry_delay_ms(error: &LlmError, attempt: usize) -> u64 {
        if let Some(retry_after) = Self::retry_after_from_error(error) {
            return retry_after
                .as_millis()
                .min(Self::MAX_RETRY_AFTER_MS as u128) as u64;
        }
        Self::RETRY_BASE_DELAY_MS * (1 << attempt)
    }

    pub async fn chat(
        &self,
        request: ChatCompletionParameters,
    ) -> Result<ChatCompletionResponse, LlmError> {
        let request = request.fix_mistral_alternating();

        let max_retries = Self::max_retries_from_env();
        let mut last_error: Option<LlmError> = None;

        for attempt in 0..=max_retries {
            match self.provider.chat(request.clone()).await {
                Ok(response) => {
                    // A non-streaming completion must contain at least one choice.
                    // Downstream tool calling and agent code rely on this invariant.
                    if response.choices.is_empty() {
                        return Err("LLM response contains no choices".into());
                    }
                    return Ok(response.extract_think_content());
                }
                Err(error) => {
                    crate::logging::log_llm_error(&request, &error, self.provider_name());

                    if attempt < max_retries && Self::is_retryable_error(&error) {
                        let delay_ms = Self::retry_delay_ms(&error, attempt);
                        warn!(
                            target: "shai_llm::client",
                            "LLM request failed (attempt {}/{}), retrying in {}ms: {}",
                            attempt + 1,
                            max_retries,
                            delay_ms,
                            error
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        last_error = Some(error);
                        continue;
                    }

                    return Err(error);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| "unknown error".into()))
    }

    pub async fn chat_stream(
        &self,
        request: ChatCompletionParameters,
    ) -> Result<LlmStream, LlmError> {
        let request = request.fix_mistral_alternating();

        let max_retries = Self::max_retries_from_env();
        let mut last_error: Option<LlmError> = None;

        for attempt in 0..=max_retries {
            match self.provider.chat_stream(request.clone()).await {
                Ok(stream) => return Ok(stream),
                Err(error) => {
                    if attempt < max_retries && Self::is_retryable_error(&error) {
                        let delay_ms = Self::retry_delay_ms(&error, attempt);
                        warn!(
                            target: "shai_llm::client",
                            "LLM stream request failed (attempt {}/{}), retrying in {}ms: {}",
                            attempt + 1,
                            max_retries,
                            delay_ms,
                            error
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        last_error = Some(error);
                        continue;
                    }

                    return Err(error);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| "unknown error".into()))
    }

    /// Read the max retries override from the `SHAI_LLM_MAX_RETRIES` env var.
    /// Falls back to [`DEFAULT_MAX_RETRIES`].
    fn max_retries_from_env() -> usize {
        std::env::var("SHAI_LLM_MAX_RETRIES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(Self::DEFAULT_MAX_RETRIES)
    }
}

pub trait ExtractThinkContent {
    /// Extract <think> content from assistant messages and move it to reasoning_content
    fn extract_think_content(self) -> ChatCompletionResponse;
}

impl ExtractThinkContent for ChatCompletionResponse {
    fn extract_think_content(mut self) -> ChatCompletionResponse {
        for choice in &mut self.choices {
            if let ChatMessage::Assistant {
                reasoning,
                reasoning_content,
                content,
                ..
            } = &mut choice.message
            {
                // Providers are split on the field name: some send `reasoning`, some
                // `reasoning_content`. Normalize onto reasoning_content, which is what
                // the rest of shai reads.
                if reasoning_content.is_none() {
                    if let Some(text) = reasoning.take().filter(|t| !t.trim().is_empty()) {
                        *reasoning_content = Some(text);
                    }
                }

                if let Some(ChatMessageContent::Text(content_text)) = content {
                    if let Some(reasoning) = THINK_REGEX
                        .captures(content_text)
                        .map(|c| c.get(1).unwrap().as_str().trim())
                    {
                        *reasoning_content = Some(reasoning.to_string());
                        let cleaned = THINK_REGEX.replace_all(content_text, "").trim().to_string();
                        *content = if cleaned.is_empty() {
                            None
                        } else {
                            Some(ChatMessageContent::Text(cleaned))
                        };
                    }
                }
            }
        }
        self
    }
}

pub trait FixMistralAlternating {
    /// Mistral enforces alternating of user/assistant which is problematic in multiturn
    /// conversation where assistant or toolcall can be cancelled by the user...
    fn fix_mistral_alternating(self) -> ChatCompletionParameters;
}

impl FixMistralAlternating for ChatCompletionParameters {
    fn fix_mistral_alternating(self) -> ChatCompletionParameters {
        if !self.model.to_lowercase().contains("mistral") {
            return self;
        }

        let mut res = self.clone();
        let (mut i, mut pos) = (0, 0);
        while i < res.messages.len() {
            match &res.messages[i] {
                ChatMessage::User { .. } => {
                    if pos % 2 != 0 {
                        res.messages.insert(
                            i,
                            ChatMessage::Assistant {
                                content: Some(ChatMessageContent::Text(
                                    "I understand.".to_string(),
                                )),
                                reasoning: None,
                                reasoning_content: None,
                                tool_calls: None,
                                refusal: None,
                                name: None,
                                audio: None,
                            },
                        );
                    }
                    pos += 1;
                }
                ChatMessage::Assistant { tool_calls, .. }
                    if tool_calls.as_ref().is_none_or(|calls| calls.is_empty()) =>
                {
                    if pos % 2 == 0 {
                        res.messages.insert(
                            i,
                            ChatMessage::User {
                                content: ChatMessageContent::Text("Go ahead.".to_string()),
                                name: None,
                            },
                        );
                    }
                    pos += 1;
                }
                _ => {}
            }
            i += 1;
        }
        res
    }
}

#[cfg(test)]
mod completion_validation_tests {
    use super::*;

    async fn request_completion(body: &str) -> Result<ChatCompletionResponse, LlmError> {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create_async()
            .await;

        let client = LlmClient {
            provider: Box::new(OpenAICompatibleProvider::new(
                "test-key".into(),
                server.url(),
            )),
        };
        let request = ChatCompletionParametersBuilder::default()
            .model("test-model".to_string())
            .messages(vec![ChatMessage::User {
                content: ChatMessageContent::Text("hello".into()),
                name: None,
            }])
            .build()
            .unwrap();

        let result = client.chat(request).await;
        mock.assert_async().await;
        result
    }

    #[tokio::test]
    async fn empty_choices_are_rejected() {
        let body = r#"{
            "id":"1","object":"chat.completion","created":0,"model":"test-model",
            "choices":[]
        }"#;

        let error = request_completion(body)
            .await
            .expect_err("an empty completion must not reach agent code");
        assert_eq!(error.to_string(), "LLM response contains no choices");
    }

    #[tokio::test]
    async fn valid_choices_are_preserved() {
        let body = r#"{
            "id":"1","object":"chat.completion","created":0,"model":"test-model",
            "choices":[{"index":0,"message":{
                "role":"assistant","content":"<think>pondering</think>answer"
            },"finish_reason":"stop"}]
        }"#;

        let response = request_completion(body).await.unwrap();
        assert_eq!(response.choices.len(), 1);
        assert!(matches!(
            &response.choices[0].message,
            ChatMessage::Assistant {
                content: Some(ChatMessageContent::Text(text)),
                reasoning_content: Some(reasoning),
                ..
            } if text == "answer" && reasoning == "pondering"
        ));
    }

    #[tokio::test]
    async fn empty_choices_are_rejected_by_structured_output_consumer() {
        use crate::tool::call_structured_output::ToolCallStructuredOutput;

        let body = r#"{
            "id":"1","object":"chat.completion","created":0,"model":"test-model",
            "choices":[]
        }"#;
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create_async()
            .await;
        let client = LlmClient {
            provider: Box::new(OpenAICompatibleProvider::new(
                "test-key".into(),
                server.url(),
            )),
        };
        let request = ChatCompletionParametersBuilder::default()
            .model("test-model".to_string())
            .messages(vec![ChatMessage::User {
                content: ChatMessageContent::Text("hello".into()),
                name: None,
            }])
            .build()
            .unwrap();

        let result = client.chat_with_tools_so(request, &ToolBox::new()).await;
        mock.assert_async().await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "LLM response contains no choices"
        );
    }
}

#[cfg(test)]
mod openai_dive_compat {
    use crate::client::ExtractThinkContent;
    use openai_dive::v1::resources::chat::{
        ChatCompletionFunction, ChatCompletionResponse, ChatCompletionTool,
        ChatCompletionToolChoice, ChatCompletionToolType, ChatMessage, ChatMessageContent,
        ImageUrlDetail,
    };

    /// 1.4.x switched `rename_all` from "lowercase" to "snake_case" on these enums.
    /// Every variant we rely on is a single word, so the wire format must be unchanged.
    #[test]
    fn role_tags_and_enums_serialize_unchanged() {
        let cases = vec![
            (
                ChatMessage::System {
                    content: ChatMessageContent::Text("s".into()),
                    name: None,
                },
                "system",
            ),
            (
                ChatMessage::User {
                    content: ChatMessageContent::Text("u".into()),
                    name: None,
                },
                "user",
            ),
            (
                ChatMessage::Developer {
                    content: ChatMessageContent::Text("d".into()),
                    name: None,
                },
                "developer",
            ),
            (
                ChatMessage::Tool {
                    content: ChatMessageContent::Text("t".into()),
                    tool_call_id: "1".into(),
                },
                "tool",
            ),
            (
                ChatMessage::Assistant {
                    content: Some(ChatMessageContent::Text("a".into())),
                    reasoning: None,
                    reasoning_content: None,
                    refusal: None,
                    name: None,
                    audio: None,
                    tool_calls: None,
                },
                "assistant",
            ),
        ];

        for (msg, expected_role) in cases {
            let json = serde_json::to_value(&msg).unwrap();
            assert_eq!(
                json["role"], expected_role,
                "role tag changed for {expected_role}"
            );
        }

        assert_eq!(
            serde_json::to_value(ChatCompletionToolType::Function).unwrap(),
            "function"
        );
        assert_eq!(
            serde_json::to_value(ChatCompletionToolChoice::Auto).unwrap(),
            "auto"
        );
        assert_eq!(
            serde_json::to_value(ChatCompletionToolChoice::None).unwrap(),
            "none"
        );
        assert_eq!(
            serde_json::to_value(ChatCompletionToolChoice::Required).unwrap(),
            "required"
        );
        assert_eq!(serde_json::to_value(ImageUrlDetail::Auto).unwrap(), "auto");
    }

    /// An assistant message must not serialize `reasoning` / `reasoning_content` when unset.
    #[test]
    fn unset_reasoning_is_not_serialized() {
        let msg = ChatMessage::Assistant {
            content: Some(ChatMessageContent::Text("hello".into())),
            reasoning: None,
            reasoning_content: None,
            refusal: None,
            name: None,
            audio: None,
            tool_calls: None,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert!(json.get("reasoning").is_none());
        assert!(json.get("reasoning_content").is_none());
    }

    /// Tool definitions must still round-trip the shape providers expect.
    #[test]
    fn tool_definition_shape_unchanged() {
        let tool = ChatCompletionTool {
            r#type: ChatCompletionToolType::Function,
            function: ChatCompletionFunction {
                name: "bash".into(),
                description: Some("run a command".into()),
                parameters: serde_json::json!({"type": "object"}),
            },
        };
        let json = serde_json::to_value(&tool).unwrap();
        assert_eq!(json["type"], "function");
        assert_eq!(json["function"]["name"], "bash");
    }

    /// Providers are split on the reasoning field name; both must land on
    /// reasoning_content, which is what the agent and TUI read.
    #[test]
    fn reasoning_field_is_normalized_onto_reasoning_content() {
        let body = r#"{
            "id":"1","object":"chat.completion","created":0,"model":"m",
            "choices":[{"index":0,"message":{
                "role":"assistant","content":"answer","reasoning":"because"
            },"finish_reason":"stop"}]
        }"#;

        let response: ChatCompletionResponse = serde_json::from_str(body).unwrap();
        let response = response.extract_think_content();

        let ChatMessage::Assistant {
            reasoning_content,
            content,
            ..
        } = &response.choices[0].message
        else {
            panic!("expected an assistant message");
        };
        assert_eq!(reasoning_content.as_deref(), Some("because"));
        assert!(matches!(content, Some(ChatMessageContent::Text(t)) if t == "answer"));
    }

    /// The pre-existing <think> extraction must keep working, and must win over
    /// a provider-supplied reasoning field.
    #[test]
    fn think_tags_still_extracted() {
        let body = r#"{
            "id":"1","object":"chat.completion","created":0,"model":"m",
            "choices":[{"index":0,"message":{
                "role":"assistant","content":"<think>pondering</think>final"
            },"finish_reason":"stop"}]
        }"#;

        let response: ChatCompletionResponse = serde_json::from_str(body).unwrap();
        let response = response.extract_think_content();

        let ChatMessage::Assistant {
            reasoning_content,
            content,
            ..
        } = &response.choices[0].message
        else {
            panic!("expected an assistant message");
        };
        assert_eq!(reasoning_content.as_deref(), Some("pondering"));
        assert!(matches!(content, Some(ChatMessageContent::Text(t)) if t == "final"));
    }
}

#[cfg(test)]
mod retry_logic {
    use super::LlmClient;
    use crate::chat::ChatError;
    use crate::error::RateLimitedError;
    use crate::provider::LlmError;
    use openai_dive::v1::error::APIError;
    use std::time::Duration;

    fn boxed<E: std::error::Error + Send + Sync + 'static>(e: E) -> LlmError {
        Box::new(e)
    }

    #[test]
    fn retry_delay_honors_retry_after() {
        let err = boxed(RateLimitedError::new(
            429,
            Some(Duration::from_secs(7)),
            "slow down".into(),
        ));
        assert_eq!(LlmClient::retry_delay_ms(&err, 0), 7_000);
        // Retry-After wins over the exponential backoff for any attempt
        assert_eq!(LlmClient::retry_delay_ms(&err, 3), 7_000);
    }

    #[test]
    fn retry_delay_caps_large_retry_after() {
        let err = boxed(RateLimitedError::new(
            429,
            Some(Duration::from_secs(3600)),
            "slow down".into(),
        ));
        assert_eq!(
            LlmClient::retry_delay_ms(&err, 0),
            LlmClient::MAX_RETRY_AFTER_MS
        );
    }

    #[test]
    fn retry_delay_falls_back_to_exponential_backoff() {
        let err = boxed(APIError::ServerError("boom".into()));
        assert_eq!(LlmClient::retry_delay_ms(&err, 0), 1_000);
        assert_eq!(LlmClient::retry_delay_ms(&err, 1), 2_000);
        assert_eq!(LlmClient::retry_delay_ms(&err, 2), 4_000);
    }

    #[test]
    fn retry_after_from_error_reads_both_wrappers() {
        let direct = boxed(RateLimitedError::new(
            503,
            Some(Duration::from_secs(3)),
            "unavailable".into(),
        ));
        assert_eq!(
            LlmClient::retry_after_from_error(&direct),
            Some(Duration::from_secs(3))
        );

        let wrapped = boxed(ChatError::RateLimited(RateLimitedError::new(
            429,
            Some(Duration::from_secs(5)),
            "limited".into(),
        )));
        assert_eq!(
            LlmClient::retry_after_from_error(&wrapped),
            Some(Duration::from_secs(5))
        );

        let none = boxed(APIError::RateLimitError("no header".into()));
        assert_eq!(LlmClient::retry_after_from_error(&none), None);
    }

    #[test]
    fn client_errors_are_not_retried() {
        for err in [
            boxed(APIError::InvalidRequestError("bad".into())),
            boxed(APIError::AuthenticationError("auth".into())),
            boxed(APIError::PermissionError("denied".into())),
            boxed(APIError::NotFoundError("missing".into())),
            boxed(APIError::UnknownError(404, "missing".into())),
        ] {
            assert!(
                !LlmClient::is_retryable_error(&err),
                "{:?} should not be retryable",
                err
            );
        }
    }

    #[test]
    fn transient_errors_are_retried() {
        for err in [
            boxed(APIError::RateLimitError("limit".into())),
            boxed(APIError::ServerError("boom".into())),
            boxed(APIError::UnknownError(500, "boom".into())),
            boxed(RateLimitedError::new(429, None, "limit".into())),
            boxed(ChatError::RateLimited(RateLimitedError::new(
                503,
                None,
                "unavailable".into(),
            ))),
        ] {
            assert!(
                LlmClient::is_retryable_error(&err),
                "{:?} should be retryable",
                err
            );
        }
    }

    #[test]
    fn chat_error_api_variant_delegates_to_api_rules() {
        let auth = boxed(ChatError::Api(APIError::AuthenticationError("auth".into())));
        assert!(!LlmClient::is_retryable_error(&auth));
        let server = boxed(ChatError::Api(APIError::ServerError("boom".into())));
        assert!(LlmClient::is_retryable_error(&server));
    }
}
