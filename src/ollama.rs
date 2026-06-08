use anyhow::Result;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

use crate::Config;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self { role: "system".into(), content: content.into() }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self { role: "user".into(), content: content.into() }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self { role: "assistant".into(), content: content.into() }
    }
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    stream: bool,
    format: Value,
    options: ChatOptions,
}

#[derive(Serialize)]
struct ChatOptions {
    temperature: f32,
}

#[derive(Deserialize)]
struct ChatResponse {
    message: Message,
}

#[derive(Serialize)]
struct PullRequest<'a> {
    model: &'a str,
    stream: bool,
}

pub struct OllamaClient {
    config: Arc<Config>,
    /// Short-timeout client for inference requests.
    http: Client,
    /// No-timeout client for model pulls (can take many minutes).
    pull_http: Client,
}

impl OllamaClient {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            config,
            http: Client::builder()
                .timeout(std::time::Duration::from_secs(45))
                .build()
                .expect("failed to build HTTP client"),
            pull_http: Client::new(),
        }
    }

    /// Pull the configured model from the Ollama registry.
    /// No-ops if the model is already present; safe to call on every startup.
    pub async fn pull_model(&self) -> Result<()> {
        let model = &self.config.ollama_model;
        tracing::info!(model, "pulling model (may take a while on first run)");

        let url = format!("{}/api/pull", self.config.ollama_url);
        self.pull_http
            .post(&url)
            .json(&PullRequest { model, stream: false })
            .send()
            .await?
            .error_for_status()?;

        tracing::info!(model, "model ready");
        Ok(())
    }

    pub async fn chat(&self, messages: &[Message]) -> Result<String> {
        let url = format!("{}/api/chat", self.config.ollama_url);

        let request = ChatRequest {
            model: &self.config.ollama_model,
            messages,
            stream: false,
            // Simple enum schema: forces a valid action kind.
            // Sub-fields are filled in by agent-side patching when the model omits them.
            format: serde_json::json!({
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": [
                            "move_to", "speak", "shout_message", "travel_to_district",
                            "enter_building", "exit_building", "perform_job", "eat",
                            "trade", "sleep", "engage"
                        ]
                    },
                    "destination":   {"type": "object"},
                    "targetAgentId": {"type": "string"},
                    "text":          {"type": "string"},
                    "districtId":    {"type": "string"},
                    "buildingId":    {"type": "string"},
                    "merchantName":  {"type": "string"},
                    "itemId":        {"type": "string"},
                    "quantity":      {"type": "integer"},
                    "location":      {"type": "object"},
                    "activity":      {"type": "string"},
                    "durationMs":    {"type": "integer"}
                },
                "required": ["kind"],
                "additionalProperties": false
            }),
            options: ChatOptions { temperature: 0.7 },
        };

        let response: ChatResponse = self
            .http
            .post(&url)
            .json(&request)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        Ok(response.message.content)
    }
}

/// True when the error looks like Ollama evicted or never had the model.
pub fn is_model_missing(e: &anyhow::Error) -> bool {
    let msg = e.to_string().to_lowercase();
    msg.contains("not found") || msg.contains("pull it") || msg.contains("404")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(msg: &str) -> anyhow::Error {
        anyhow::anyhow!("{}", msg)
    }

    #[test]
    fn model_missing_detects_not_found() {
        assert!(is_model_missing(&err("model not found")));
        assert!(is_model_missing(&err("404 Not Found")));
        assert!(is_model_missing(&err("please pull it first")));
    }

    #[test]
    fn model_missing_ignores_other_errors() {
        assert!(!is_model_missing(&err("connection refused")));
        assert!(!is_model_missing(&err("timeout")));
        assert!(!is_model_missing(&err("500 Internal Server Error")));
    }

    #[test]
    fn message_constructors() {
        let s = Message::system("sys");
        assert_eq!(s.role, "system");
        assert_eq!(s.content, "sys");

        let u = Message::user("usr");
        assert_eq!(u.role, "user");

        let a = Message::assistant("ast");
        assert_eq!(a.role, "assistant");
    }
}
