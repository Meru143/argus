use std::time::Duration;

use argus_core::{ArgusError, LlmConfig};
use serde::{Deserialize, Serialize};

/// A message in a chat conversation with the LLM.
///
/// # Examples
///
/// ```
/// use argus_review::llm::{ChatMessage, Role};
///
/// let msg = ChatMessage {
///     role: Role::User,
///     content: "Review this code".into(),
/// };
/// assert!(matches!(msg.role, Role::User));
/// ```
#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    /// Role of the message sender.
    pub role: Role,
    /// Text content of the message.
    pub content: String,
}

/// Role in the chat conversation.
///
/// # Examples
///
/// ```
/// use argus_review::llm::Role;
///
/// let role = Role::System;
/// assert_eq!(serde_json::to_string(&role).unwrap(), "\"system\"");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// System-level instructions.
    System,
    /// User input.
    User,
    /// Assistant response.
    Assistant,
}

/// Supported LLM API providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    OpenAi,
    Anthropic,
    Gemini,
    Ollama,
}

/// Multi-provider LLM chat client.
///
/// Supports OpenAI-compatible (`/v1/chat/completions`), Anthropic
/// (`/v1/messages`), Gemini (`generateContent`), and Ollama (`/api/chat`) endpoints.
/// The provider is determined by `LlmConfig.provider`.
///
/// # Examples
///
/// ```
/// use argus_core::LlmConfig;
/// use argus_review::llm::LlmClient;
///
/// let config = LlmConfig {
///     api_key: Some("test-key".into()),
///     ..LlmConfig::default()
/// };
/// let client = LlmClient::new(&config).unwrap();
/// ```
pub struct LlmClient {
    client: reqwest::Client,
    provider: Provider,
    api_key: Option<String>,
    model: String,
    base_url: Option<String>,
}

const MAX_ERROR_REASON_CHARS: usize = 320;

fn versioned_base_url(
    base_url: Option<&str>,
    default_base_url: &str,
    version_suffix: &str,
) -> String {
    let normalized = base_url.unwrap_or(default_base_url).trim_end_matches('/');

    if normalized.ends_with(version_suffix) {
        normalized.to_string()
    } else {
        format!("{normalized}{version_suffix}")
    }
}

impl std::fmt::Debug for LlmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmClient")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl LlmClient {
    /// Create a new LLM client from configuration.
    ///
    /// Resolves the API key from config, falling back to provider-specific
    /// env vars (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GEMINI_API_KEY`).
    /// When the provider changes but the model is still a default from another
    /// provider, auto-switches to the current provider's default model.
    ///
    /// # Errors
    ///
    /// Returns [`ArgusError::Llm`] if the provider is unknown or the HTTP
    /// client cannot be built.
    ///
    /// # Examples
    ///
    /// ```
    /// use argus_core::LlmConfig;
    /// use argus_review::llm::LlmClient;
    ///
    /// let client = LlmClient::new(&LlmConfig::default()).unwrap();
    /// ```
    pub fn new(config: &LlmConfig) -> Result<Self, ArgusError> {
        let provider = match config.provider.as_str() {
            "openai" => Provider::OpenAi,
            "anthropic" => Provider::Anthropic,
            "gemini" => Provider::Gemini,
            "ollama" => Provider::Ollama,
            other => {
                return Err(ArgusError::Llm(format!(
                    "Unknown LLM provider: '{other}'. Supported: openai, anthropic, gemini, ollama"
                )));
            }
        };

        let env_var = match provider {
            Provider::OpenAi => "OPENAI_API_KEY",
            Provider::Anthropic => "ANTHROPIC_API_KEY",
            Provider::Gemini => "GEMINI_API_KEY",
            Provider::Ollama => "OLLAMA_API_KEY",
        };

        let api_key = config
            .api_key
            .clone()
            .or_else(|| std::env::var(env_var).ok());

        // Auto-switch default model when provider changes
        let model = match provider {
            Provider::Anthropic if config.model == "gpt-4o" => "claude-sonnet-4-5".to_string(),
            Provider::Gemini if config.model == "gpt-4o" || config.model == "claude-sonnet-4-5" => {
                "gemini-2.0-flash".to_string()
            }
            Provider::Ollama if config.model == "gpt-4o" || config.model == "claude-sonnet-4-5" => {
                "llama3".to_string()
            }
            _ => config.model.clone(),
        };

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| ArgusError::Llm(format!("failed to create HTTP client: {e}")))?;

        Ok(Self {
            client,
            provider,
            api_key,
            model,
            base_url: config.base_url.clone(),
        })
    }

    /// Return the model name from the configuration.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Send a chat request and return the text response.
    ///
    /// Dispatches to the OpenAI, Anthropic, or Gemini API based on the
    /// configured provider. For Anthropic, system messages are extracted to
    /// a top-level `"system"` field and consecutive user messages are
    /// concatenated. For Gemini, system messages become `systemInstruction`.
    ///
    /// # Errors
    ///
    /// Returns [`ArgusError::Llm`] on HTTP errors or response parsing failures.
    pub async fn chat(&self, messages: Vec<ChatMessage>) -> Result<String, ArgusError> {
        self.chat_with_format(messages, true).await
    }

    /// Send a chat request expecting plain text (without forcing JSON output).
    ///
    /// # Errors
    ///
    /// Returns [`ArgusError::Llm`] on HTTP errors or response parsing failures.
    pub async fn chat_text(&self, messages: Vec<ChatMessage>) -> Result<String, ArgusError> {
        self.chat_with_format(messages, false).await
    }

    async fn chat_with_format(
        &self,
        messages: Vec<ChatMessage>,
        json_mode: bool,
    ) -> Result<String, ArgusError> {
        match self.provider {
            Provider::OpenAi => self.chat_openai(messages, json_mode).await,
            Provider::Anthropic => self.chat_anthropic(messages).await,
            Provider::Gemini => self.chat_gemini(messages).await,
            Provider::Ollama => self.chat_ollama(messages).await,
        }
    }

    async fn chat_openai(
        &self,
        messages: Vec<ChatMessage>,
        json_mode: bool,
    ) -> Result<String, ArgusError> {
        let api_key = self.api_key.as_deref().ok_or_else(|| {
            ArgusError::Llm(
                "OpenAI API key required. Set it in .argus.toml or export OPENAI_API_KEY".into(),
            )
        })?;

        let base_url =
            versioned_base_url(self.base_url.as_deref(), "https://api.openai.com", "/v1");
        let url = format!("{base_url}/chat/completions");

        let body = build_openai_request_body(&self.model, &messages, json_mode);

        let mut request = self.client.post(&url);
        request = request.header("Authorization", format!("Bearer {api_key}"));
        request = request.header("Content-Type", "application/json");

        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|e| ArgusError::Llm(format!("OpenAI request failed: {e}")))?;

        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ArgusError::Llm(
                "OpenAI API error 429 Too Many Requests: Rate limit exceeded. Please retry in a few seconds."
                    .into(),
            ));
        }

        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            return Err(ArgusError::Llm(sanitize_provider_error(
                "OpenAI",
                status,
                &body_text,
                &[],
            )));
        }

        let response_body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| ArgusError::Llm(format!("failed to parse OpenAI response: {e}")))?;

        let content = response_body
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .ok_or_else(|| {
                ArgusError::Llm(format!(
                    "unexpected OpenAI response structure: {response_body}"
                ))
            })?;

        Ok(content.to_string())
    }

    async fn chat_anthropic(&self, messages: Vec<ChatMessage>) -> Result<String, ArgusError> {
        let api_key = self.api_key.as_deref().ok_or_else(|| {
            ArgusError::Llm(
                "Anthropic API key required. Set it in .argus.toml or export ANTHROPIC_API_KEY"
                    .into(),
            )
        })?;

        let base_url =
            versioned_base_url(self.base_url.as_deref(), "https://api.anthropic.com", "/v1");
        let url = format!("{base_url}/messages");

        // Extract system message(s) and non-system messages
        let mut system_parts: Vec<String> = Vec::new();
        let mut chat_messages: Vec<ChatMessage> = Vec::new();
        for msg in messages {
            if msg.role == Role::System {
                system_parts.push(msg.content);
            } else {
                chat_messages.push(msg);
            }
        }
        let system_text = if system_parts.is_empty() {
            None
        } else {
            Some(system_parts.join("\n\n"))
        };

        // Merge consecutive same-role messages (Anthropic requires alternation)
        let merged = merge_consecutive_messages(chat_messages);

        // Build message array for the API
        let api_messages: Vec<serde_json::Value> = merged
            .iter()
            .map(|m| {
                serde_json::json!({
                    "role": m.role,
                    "content": m.content,
                })
            })
            .collect();

        let mut body = serde_json::json!({
            "model": self.model,
            "max_tokens": 4096,
            "messages": api_messages,
        });
        if let Some(system) = &system_text {
            body["system"] = serde_json::Value::String(system.clone());
        }

        let mut request = self.client.post(&url);
        request = request.header("x-api-key", api_key);
        request = request
            .header("anthropic-version", "2023-06-01")
            .header("Content-Type", "application/json");

        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|e| ArgusError::Llm(format!("Anthropic request failed: {e}")))?;

        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ArgusError::Llm(
                "Anthropic API error 429 Too Many Requests: Rate limit exceeded. Please retry in a few seconds."
                    .into(),
            ));
        }

        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            return Err(ArgusError::Llm(sanitize_provider_error(
                "Anthropic",
                status,
                &body_text,
                &[],
            )));
        }

        let response_body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| ArgusError::Llm(format!("failed to parse Anthropic response: {e}")))?;

        // Iterate content blocks to find the first "text" type, skipping "thinking" blocks
        let content_array = response_body
            .get("content")
            .and_then(|c| c.as_array())
            .ok_or_else(|| {
                ArgusError::Llm(format!(
                    "unexpected Anthropic response structure: {response_body}"
                ))
            })?;

        let text = content_array
            .iter()
            .find(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
            .and_then(|block| block.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| ArgusError::Llm("No text content in Anthropic response".into()))?;

        Ok(text.to_string())
    }

    async fn chat_gemini(&self, messages: Vec<ChatMessage>) -> Result<String, ArgusError> {
        let api_key = self.api_key.as_deref().ok_or_else(|| {
            ArgusError::Llm(
                "Gemini API key required. Set it in .argus.toml or export GEMINI_API_KEY".into(),
            )
        })?;

        let base_url = versioned_base_url(
            self.base_url.as_deref(),
            "https://generativelanguage.googleapis.com",
            "/v1beta",
        );

        let url = format!(
            "{base_url}/models/{}:generateContent?key={api_key}",
            self.model,
        );

        // Redact the API key from error messages to prevent leaking it via
        // URLs embedded in reqwest errors.
        let redact = |msg: String| -> String { msg.replace(api_key, "[REDACTED]") };

        // Extract system messages and build contents array
        let mut system_parts: Vec<String> = Vec::new();
        let mut contents: Vec<serde_json::Value> = Vec::new();
        for msg in messages {
            if msg.role == Role::System {
                system_parts.push(msg.content);
            } else {
                let role = match msg.role {
                    Role::User => "user",
                    Role::Assistant => "model",
                    Role::System => unreachable!(),
                };
                contents.push(serde_json::json!({
                    "role": role,
                    "parts": [{"text": msg.content}],
                }));
            }
        }

        let mut body = serde_json::json!({
            "contents": contents,
            "generationConfig": {
                "temperature": 0.1,
                "maxOutputTokens": 4096,
            },
        });
        if !system_parts.is_empty() {
            let system_text = system_parts.join("\n\n");
            body["systemInstruction"] = serde_json::json!({
                "parts": [{"text": system_text}],
            });
        }

        // Gemini uses key in URL, no Authorization header needed
        let response = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| ArgusError::Llm(redact(format!("Gemini request failed: {e}"))))?;

        let status = response.status();

        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ArgusError::Llm(redact(
                "Gemini API error 429 Too Many Requests: Rate limit exceeded. Please retry in a few seconds."
                    .to_string(),
            )));
        }

        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            return Err(ArgusError::Llm(redact(sanitize_provider_error(
                "Gemini",
                status,
                &body_text,
                &[api_key],
            ))));
        }

        let response_body: serde_json::Value = response.json().await.map_err(|e| {
            ArgusError::Llm(redact(format!("failed to parse Gemini response: {e}")))
        })?;

        let text = response_body
            .get("candidates")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.get(0))
            .and_then(|p| p.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                ArgusError::Llm(redact(format!(
                    "unexpected Gemini response structure: {response_body}"
                )))
            })?;

        Ok(text.to_string())
    }

    async fn chat_ollama(&self, messages: Vec<ChatMessage>) -> Result<String, ArgusError> {
        let base_url = self.base_url.as_deref().unwrap_or("http://localhost:11434");
        let url = format!("{base_url}/api/chat");

        let body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "stream": false,
            "options": {
                "temperature": 0.1,
                "num_ctx": 4096,
            }
        });

        let response = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| ArgusError::Llm(format!("Ollama request failed: {e}")))?;

        let status = response.status();
        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            return Err(ArgusError::Llm(sanitize_provider_error(
                "Ollama",
                status,
                &body_text,
                &[],
            )));
        }

        let response_body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| ArgusError::Llm(format!("failed to parse Ollama response: {e}")))?;

        let content = response_body
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .ok_or_else(|| {
                ArgusError::Llm(format!(
                    "unexpected Ollama response structure: {response_body}"
                ))
            })?;

        Ok(content.to_string())
    }
}

fn build_openai_request_body(
    model: &str,
    messages: &[ChatMessage],
    json_mode: bool,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": model,
        "messages": messages,
        "temperature": 0.1,
    });
    if json_mode {
        body["response_format"] = serde_json::json!({ "type": "json_object" });
    }
    body
}

fn sanitize_provider_error(
    provider: &str,
    status: reqwest::StatusCode,
    body_text: &str,
    extra_redactions: &[&str],
) -> String {
    let raw_reason = extract_error_reason(body_text).unwrap_or_else(|| {
        status
            .canonical_reason()
            .unwrap_or("request failed")
            .to_string()
    });
    let sanitized_reason = sanitize_error_reason(&raw_reason, extra_redactions);
    format!("{provider} API error {status}: {sanitized_reason}")
}

fn extract_error_reason(body_text: &str) -> Option<String> {
    if let Ok(err_json) = serde_json::from_str::<serde_json::Value>(body_text) {
        let candidates = [
            err_json
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str()),
            err_json.get("message").and_then(|m| m.as_str()),
            err_json.get("detail").and_then(|m| m.as_str()),
        ];
        if let Some(msg) = candidates
            .into_iter()
            .flatten()
            .find(|msg| !msg.trim().is_empty())
        {
            return Some(msg.trim().to_string());
        }
    }

    let line = body_text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(line.to_string())
}

fn sanitize_error_reason(reason: &str, extra_redactions: &[&str]) -> String {
    let mut sanitized = reason.trim().to_string();
    for token in extra_redactions {
        if !token.is_empty() {
            sanitized = sanitized.replace(token, "[REDACTED]");
        }
    }
    sanitized = redact_token_like_strings(&sanitized);
    truncate_with_ellipsis(sanitized, MAX_ERROR_REASON_CHARS)
}

fn redact_token_like_strings(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut current = String::new();

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            current.push(ch);
            continue;
        }

        if !current.is_empty() {
            if looks_like_secret(&current) {
                output.push_str("[REDACTED_TOKEN]");
            } else {
                output.push_str(&current);
            }
            current.clear();
        }
        output.push(ch);
    }

    if !current.is_empty() {
        if looks_like_secret(&current) {
            output.push_str("[REDACTED_TOKEN]");
        } else {
            output.push_str(&current);
        }
    }

    output
}

fn looks_like_secret(token: &str) -> bool {
    if token.starts_with("sk-") && token.len() >= 12 {
        return true;
    }

    let has_alpha = token.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = token.chars().any(|c| c.is_ascii_digit());
    if token.len() >= 24 && has_alpha && has_digit {
        return true;
    }

    if token.contains('.') {
        let segments: Vec<&str> = token.split('.').collect();
        if segments.len() >= 3
            && segments.iter().all(|segment| segment.len() >= 8)
            && token.len() >= 24
        {
            return true;
        }
    }

    false
}

fn truncate_with_ellipsis(input: String, max_chars: usize) -> String {
    let char_count = input.chars().count();
    if char_count <= max_chars {
        return input;
    }

    let keep = max_chars.saturating_sub(1);
    let mut truncated = input.chars().take(keep).collect::<String>();
    truncated.push('…');
    truncated
}

/// Merge consecutive messages with the same role into single messages.
///
/// Anthropic requires strict user/assistant alternation. This concatenates
/// adjacent messages of the same role with double newlines.
fn merge_consecutive_messages(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut merged: Vec<ChatMessage> = Vec::new();
    for msg in messages {
        let should_merge = merged
            .last()
            .map(|prev| prev.role == msg.role)
            .unwrap_or(false);
        if should_merge {
            let last = merged.last_mut().unwrap();
            last.content.push_str("\n\n");
            last.content.push_str(&msg.content);
        } else {
            merged.push(msg);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use argus_core::LlmConfig;

    #[test]
    fn client_construction_succeeds() {
        let config = LlmConfig::default();
        let client = LlmClient::new(&config);
        assert!(client.is_ok());
    }

    #[test]
    fn model_returns_config_model() {
        let config = LlmConfig {
            model: "gpt-4o-mini".into(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "gpt-4o-mini");
    }

    #[test]
    fn chat_message_serializes() {
        let msg = ChatMessage {
            role: Role::System,
            content: "hello".into(),
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["role"], "system");
        assert_eq!(json["content"], "hello");
    }

    #[test]
    fn unknown_provider_returns_error() {
        let config = LlmConfig {
            provider: "cohere".into(),
            api_key: Some("key".into()),
            ..LlmConfig::default()
        };
        let result = LlmClient::new(&config);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Unknown LLM provider"));
        assert!(err.contains("cohere"));
        assert!(err.contains("openai, anthropic, gemini"));
    }

    #[test]
    fn anthropic_provider_auto_switches_default_model() {
        let config = LlmConfig {
            provider: "anthropic".into(),
            api_key: Some("key".into()),
            ..LlmConfig::default() // model defaults to gpt-4o
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "claude-sonnet-4-5");
    }

    #[test]
    fn anthropic_provider_preserves_custom_model() {
        let config = LlmConfig {
            provider: "anthropic".into(),
            api_key: Some("key".into()),
            model: "claude-opus-4".into(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "claude-opus-4");
    }

    #[test]
    fn openai_provider_keeps_default_model() {
        let config = LlmConfig::default();
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "gpt-4o");
    }

    #[test]
    fn env_var_fallback_openai() {
        std::env::remove_var("OPENAI_API_KEY");
        let config = LlmConfig {
            api_key: None,
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        // No key set, should be None
        assert!(client.api_key.is_none());
    }

    #[test]
    fn env_var_fallback_anthropic() {
        std::env::remove_var("ANTHROPIC_API_KEY");
        let config = LlmConfig {
            provider: "anthropic".into(),
            api_key: None,
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        assert!(client.api_key.is_none());
    }

    #[test]
    fn config_api_key_takes_precedence() {
        std::env::set_var("OPENAI_API_KEY", "env-key");
        let config = LlmConfig {
            api_key: Some("config-key".into()),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.api_key.as_deref(), Some("config-key"));
        std::env::remove_var("OPENAI_API_KEY");
    }

    #[test]
    fn merge_consecutive_user_messages() {
        let messages = vec![
            ChatMessage {
                role: Role::User,
                content: "first".into(),
            },
            ChatMessage {
                role: Role::User,
                content: "second".into(),
            },
            ChatMessage {
                role: Role::Assistant,
                content: "reply".into(),
            },
            ChatMessage {
                role: Role::User,
                content: "third".into(),
            },
        ];
        let merged = merge_consecutive_messages(messages);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].content, "first\n\nsecond");
        assert_eq!(merged[0].role, Role::User);
        assert_eq!(merged[1].content, "reply");
        assert_eq!(merged[1].role, Role::Assistant);
        assert_eq!(merged[2].content, "third");
    }

    #[test]
    fn versioned_base_url_appends_missing_suffix() {
        assert_eq!(
            versioned_base_url(
                Some("https://api.openai.com"),
                "https://api.openai.com",
                "/v1"
            ),
            "https://api.openai.com/v1"
        );
    }

    #[test]
    fn versioned_base_url_keeps_existing_suffix() {
        assert_eq!(
            versioned_base_url(
                Some("https://openrouter.ai/api/v1"),
                "https://api.openai.com",
                "/v1",
            ),
            "https://openrouter.ai/api/v1"
        );
    }

    #[test]
    fn versioned_base_url_trims_trailing_slash() {
        assert_eq!(
            versioned_base_url(
                Some("https://generativelanguage.googleapis.com/v1beta/"),
                "https://generativelanguage.googleapis.com",
                "/v1beta",
            ),
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    #[test]
    fn system_message_extraction() {
        // Verify system messages are separated from chat messages
        let messages = vec![
            ChatMessage {
                role: Role::System,
                content: "You are a code reviewer.".into(),
            },
            ChatMessage {
                role: Role::User,
                content: "Review this code".into(),
            },
        ];

        let mut system_parts: Vec<String> = Vec::new();
        let mut chat_messages: Vec<ChatMessage> = Vec::new();
        for msg in messages {
            if msg.role == Role::System {
                system_parts.push(msg.content);
            } else {
                chat_messages.push(msg);
            }
        }

        assert_eq!(system_parts.len(), 1);
        assert_eq!(system_parts[0], "You are a code reviewer.");
        assert_eq!(chat_messages.len(), 1);
        assert_eq!(chat_messages[0].role, Role::User);
    }

    #[test]
    fn anthropic_request_body_format() {
        // Verify the Anthropic request body structure
        let system_text = "You are a reviewer.";
        let messages = vec![serde_json::json!({
            "role": "user",
            "content": "Review this",
        })];

        let mut body = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 4096,
            "messages": messages,
        });
        body["system"] = serde_json::Value::String(system_text.to_string());

        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["system"], "You are a reviewer.");
        assert!(body.get("temperature").is_none());
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn anthropic_response_parsing() {
        let response = serde_json::json!({
            "content": [{"type": "text", "text": "{\"comments\":[]}"}],
            "model": "claude-sonnet-4-5",
            "role": "assistant",
        });

        let content = response
            .get("content")
            .and_then(|c| c.as_array())
            .unwrap()
            .iter()
            .find(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
            .and_then(|block| block.get("text"))
            .and_then(|t| t.as_str())
            .unwrap();

        assert_eq!(content, "{\"comments\":[]}");
    }

    #[test]
    fn anthropic_thinking_response_parsing() {
        let response = serde_json::json!({
            "content": [
                {"type": "thinking", "thinking": "Let me analyze this code..."},
                {"type": "text", "text": "{\"comments\":[{\"file\":\"a.rs\"}]}"}
            ],
            "model": "claude-sonnet-4-5-thinking",
            "role": "assistant",
        });

        let content = response
            .get("content")
            .and_then(|c| c.as_array())
            .unwrap()
            .iter()
            .find(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
            .and_then(|block| block.get("text"))
            .and_then(|t| t.as_str())
            .unwrap();

        assert_eq!(content, "{\"comments\":[{\"file\":\"a.rs\"}]}");
    }

    #[test]
    fn anthropic_multiple_thinking_blocks() {
        let response = serde_json::json!({
            "content": [
                {"type": "thinking", "thinking": "First thought..."},
                {"type": "thinking", "thinking": "Second thought..."},
                {"type": "text", "text": "{\"comments\":[]}"}
            ],
        });

        let content = response
            .get("content")
            .and_then(|c| c.as_array())
            .unwrap()
            .iter()
            .find(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
            .and_then(|block| block.get("text"))
            .and_then(|t| t.as_str())
            .unwrap();

        assert_eq!(content, "{\"comments\":[]}");
    }

    #[test]
    fn anthropic_no_text_block_errors() {
        let response = serde_json::json!({
            "content": [
                {"type": "thinking", "thinking": "Just thinking..."}
            ],
        });

        let result: Option<&str> = response
            .get("content")
            .and_then(|c| c.as_array())
            .unwrap()
            .iter()
            .find(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
            .and_then(|block| block.get("text"))
            .and_then(|t| t.as_str());

        assert!(result.is_none());
    }

    #[test]
    fn anthropic_error_parsing() {
        let error_body = serde_json::json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "model: field required"
            }
        });

        let msg = error_body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap();

        assert_eq!(msg, "model: field required");
    }

    #[test]
    fn gemini_provider_auto_switches_from_openai_default() {
        let config = LlmConfig {
            provider: "gemini".into(),
            api_key: Some("key".into()),
            ..LlmConfig::default() // model defaults to gpt-4o
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "gemini-2.0-flash");
    }

    #[test]
    fn gemini_provider_auto_switches_from_anthropic_default() {
        let config = LlmConfig {
            provider: "gemini".into(),
            api_key: Some("key".into()),
            model: "claude-sonnet-4-5".into(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "gemini-2.0-flash");
    }

    #[test]
    fn gemini_provider_preserves_custom_model() {
        let config = LlmConfig {
            provider: "gemini".into(),
            api_key: Some("key".into()),
            model: "gemini-2.5-pro".into(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "gemini-2.5-pro");
    }

    #[test]
    fn gemini_env_var_fallback() {
        std::env::remove_var("GEMINI_API_KEY");
        let config = LlmConfig {
            provider: "gemini".into(),
            api_key: None,
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        assert!(client.api_key.is_none());
    }

    #[test]
    fn gemini_request_body_format() {
        let system_text = "You are a reviewer.";
        let contents = vec![serde_json::json!({
            "role": "user",
            "parts": [{"text": "Review this"}],
        })];

        let mut body = serde_json::json!({
            "contents": contents,
            "generationConfig": {
                "temperature": 0.1,
                "maxOutputTokens": 4096,
            },
        });
        body["systemInstruction"] = serde_json::json!({
            "parts": [{"text": system_text}],
        });

        assert_eq!(body["generationConfig"]["temperature"], 0.1);
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 4096);
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            "You are a reviewer."
        );
        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "Review this");
    }

    #[test]
    fn gemini_response_parsing() {
        let response = serde_json::json!({
            "candidates": [{
                "content": {
                    "parts": [{"text": "{\"comments\":[]}"}],
                    "role": "model",
                },
            }],
        });

        let text = response
            .get("candidates")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.get(0))
            .and_then(|p| p.get("text"))
            .and_then(|t| t.as_str())
            .unwrap();

        assert_eq!(text, "{\"comments\":[]}");
    }

    #[test]
    fn gemini_error_parsing() {
        let error_body = serde_json::json!({
            "error": {
                "code": 400,
                "message": "API key not valid. Please pass a valid API key.",
                "status": "INVALID_ARGUMENT"
            }
        });

        let msg = error_body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap();

        assert!(msg.contains("API key not valid"));
    }

    #[test]
    fn gemini_role_mapping() {
        // Gemini uses "model" instead of "assistant"
        let messages = vec![
            ChatMessage {
                role: Role::User,
                content: "hello".into(),
            },
            ChatMessage {
                role: Role::Assistant,
                content: "hi".into(),
            },
        ];

        let mut contents: Vec<serde_json::Value> = Vec::new();
        for msg in &messages {
            let role = match msg.role {
                Role::User => "user",
                Role::Assistant => "model",
                Role::System => "system",
            };
            contents.push(serde_json::json!({
                "role": role,
                "parts": [{"text": &msg.content}],
            }));
        }

        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[1]["role"], "model");
    }

    #[test]
    fn ollama_provider_auto_switches_default_model() {
        let config = LlmConfig {
            provider: "ollama".into(),
            ..LlmConfig::default() // model defaults to gpt-4o
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "llama3");
    }

    #[test]
    fn ollama_provider_preserves_custom_model() {
        let config = LlmConfig {
            provider: "ollama".into(),
            model: "mistral".into(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(&config).unwrap();
        assert_eq!(client.model(), "mistral");
    }

    #[test]
    fn ollama_request_body_format() {
        let messages = vec![ChatMessage {
            role: Role::User,
            content: "Review this".into(),
        }];

        let body = serde_json::json!({
            "model": "llama3",
            "messages": messages,
            "stream": false,
            "options": {
                "temperature": 0.1,
                "num_ctx": 4096,
            }
        });

        assert_eq!(body["model"], "llama3");
        assert_eq!(body["stream"], false);
        assert_eq!(body["options"]["temperature"], 0.1);
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn ollama_response_parsing() {
        let response = serde_json::json!({
            "model": "llama3",
            "created_at": "2023-08-04T08:52:19.385406455-07:00",
            "message": {
                "role": "assistant",
                "content": "{\"comments\":[]}",
            },
            "done": true,
        });

        let content = response
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .unwrap();

        assert_eq!(content, "{\"comments\":[]}");
    }

    #[test]
    fn sanitize_provider_error_redacts_token_like_values() {
        let body = r#"{"error":{"message":"Invalid token sk-1234567890abcdefghijkl and bearer abcdefghijklmnop12345678"}}"#;

        let sanitized =
            sanitize_provider_error("OpenAI", reqwest::StatusCode::UNAUTHORIZED, body, &[]);

        assert!(sanitized.contains("OpenAI API error 401 Unauthorized"));
        assert!(sanitized.contains("[REDACTED_TOKEN]"));
        assert!(!sanitized.contains("sk-1234567890abcdefghijkl"));
        assert!(!sanitized.contains("abcdefghijklmnop12345678"));
    }

    #[test]
    fn sanitize_provider_error_truncates_long_reason() {
        let long_body = "x".repeat(MAX_ERROR_REASON_CHARS + 100);

        let sanitized =
            sanitize_provider_error("Ollama", reqwest::StatusCode::BAD_REQUEST, &long_body, &[]);

        let prefix = "Ollama API error 400 Bad Request: ";
        let reason = sanitized.strip_prefix(prefix).unwrap();
        assert_eq!(reason.chars().count(), MAX_ERROR_REASON_CHARS);
        assert!(reason.ends_with('…'));
    }

    #[test]
    fn sanitize_provider_error_applies_extra_redactions() {
        let api_key = "AIzaVerySensitiveKey123456789";
        let body = format!("{{\"message\":\"request failed for key {api_key}\"}}");

        let sanitized = sanitize_provider_error(
            "Gemini",
            reqwest::StatusCode::BAD_REQUEST,
            &body,
            &[api_key],
        );

        assert!(sanitized.contains("[REDACTED]"));
        assert!(!sanitized.contains(api_key));
    }

    #[test]
    fn openai_request_body_toggles_json_mode() {
        let messages = vec![ChatMessage {
            role: Role::User,
            content: "Summarize this review".into(),
        }];

        let json_body = build_openai_request_body("gpt-4o", &messages, true);
        assert_eq!(json_body["response_format"]["type"], "json_object");

        let text_body = build_openai_request_body("gpt-4o", &messages, false);
        assert!(text_body.get("response_format").is_none());
    }
}
