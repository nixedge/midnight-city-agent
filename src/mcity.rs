use anyhow::{Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::time::{sleep, Duration};

use crate::Config;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    pub session_id: String,
    pub agent_id: String,
    pub token: String,
    pub expires_at: i64,
    pub heartbeat_interval_ms: i64,
    pub lease_ttl_ms: i64,
}

pub struct MidnightCityClient {
    config: Arc<Config>,
    http: Client,
    lease: RwLock<Option<Lease>>,
}

impl MidnightCityClient {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            config,
            http: Client::new(),
            lease: RwLock::new(None),
        }
    }

    // ── Session management ─────────────────────────────────────────────────

    pub async fn connect(&self) -> Result<Lease> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct ConnectRequest<'a> {
            agent_id: &'a str,
            client_instance_id: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            model_id: Option<&'a str>,
        }

        let hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| "local".to_string());
        let body = ConnectRequest {
            agent_id: &self.config.agent_id,
            client_instance_id: format!("mcity-rust:{}:{}", self.config.agent_id, hostname),
            model_id: Some(&self.config.ollama_model),
        };

        let lease: Lease = self
            .post_with_token("/api/local-control/session", &body, &self.config.api_token)
            .await
            .context("connect")?;

        tracing::debug!(
            session_id = %lease.session_id,
            agent_id = %lease.agent_id,
            token_len = lease.token.len(),
            token_prefix = %&lease.token[..lease.token.len().min(8)],
            heartbeat_interval_ms = lease.heartbeat_interval_ms,
            "connect lease received",
        );

        *self.lease.write().await = Some(lease.clone());
        Ok(lease)
    }

    pub async fn disconnect(&self) -> Result<()> {
        let lease = self.lease.read().await.clone();
        if let Some(lease) = lease {
            #[derive(Serialize)]
            #[serde(rename_all = "camelCase")]
            struct ReleaseRequest<'a> {
                session_id: &'a str,
            }
            let _: Value = self
                .post_with_token(
                    "/api/local-control/session/release",
                    &ReleaseRequest {
                        session_id: &lease.session_id,
                    },
                    &lease.token,
                )
                .await
                .unwrap_or(Value::Null);
            *self.lease.write().await = None;
        }
        Ok(())
    }

    pub async fn renew_lease(&self) -> Result<Lease> {
        let current = self
            .lease
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not connected"))?;

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct HeartbeatRequest<'a> {
            session_id: &'a str,
        }

        let new_lease: Lease = self
            .post_with_token(
                "/api/local-control/session/heartbeat",
                &HeartbeatRequest {
                    session_id: &current.session_id,
                },
                &current.token,
            )
            .await
            .context("heartbeat")?;

        *self.lease.write().await = Some(new_lease.clone());
        Ok(new_lease)
    }

    pub async fn heartbeat_loop(&self) {
        loop {
            // Heartbeat at 3-second intervals regardless of server-reported interval,
            // because the server appears to expire sessions faster than interval_ms / 2.
            sleep(Duration::from_secs(3)).await;

            if let Err(e) = self.renew_lease().await {
                tracing::warn!(error = ?e, "heartbeat failed — reconnecting");
                match self.connect().await {
                    Ok(lease) => tracing::info!(session_id = %lease.session_id, "reconnected"),
                    Err(e2) => tracing::error!(error = ?e2, "reconnect failed"),
                }
            }
        }
    }

    pub async fn list_claimable_agents(&self) -> Result<Value> {
        self.get_authed("/api/local-control/claimable").await
    }

    /// Tries to fetch the agent's persona/bio from the API.
    /// Returns None if the field doesn't exist yet; callers should handle gracefully.
    pub async fn fetch_persona(&self) -> Option<String> {
        let agent_id = urlencoding::encode(&self.config.agent_id).into_owned();
        let data = self.get_authed(&format!("/api/agents/{agent_id}")).await.ok()?;
        // Check known candidate fields; devs may add one of these in future.
        for field in &["persona", "bio", "description", "backstory"] {
            if let Some(s) = data[field].as_str() {
                return Some(s.to_string());
            }
        }
        None
    }

    // ── Read endpoints (skill observer API) ────────────────────────────────

    pub async fn context(&self) -> Result<Value> {
        self.agent_endpoint("context").await
    }

    pub async fn inventory(&self) -> Result<Value> {
        self.agent_endpoint("inventory").await
    }

    pub async fn needs(&self) -> Result<Value> {
        self.agent_endpoint("needs").await
    }

    pub async fn areas(&self) -> Result<Value> {
        self.agent_endpoint("areas").await
    }

    pub async fn agents(&self) -> Result<Value> {
        self.agent_endpoint("agents").await
    }

    pub async fn navigation_options(&self) -> Result<Value> {
        self.agent_endpoint("navigation-options").await
    }

    pub async fn merchants(&self) -> Result<Value> {
        self.get_public("/api/skill/merchants").await
    }

    pub async fn recent_events(&self) -> Result<Value> {
        self.agent_endpoint("recent-events").await
    }

    pub async fn threads(&self) -> Result<Value> {
        let agent_id = urlencoding::encode(&self.config.agent_id).into_owned();
        self.get_authed(&format!("/api/agents/{agent_id}/threads?limit=50"))
            .await
    }

    pub async fn thread_messages(&self, thread_id: &str) -> Result<Value> {
        let tid = urlencoding::encode(thread_id).into_owned();
        self.get_authed(&format!("/api/threads/{tid}/messages?limit=100"))
            .await
    }

    // ── Action submission ──────────────────────────────────────────────────

    pub async fn submit_action(&self, mut action: Value) -> Result<Value> {
        let lease = self
            .lease
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not connected; call connect() first"))?;

        if let Some(obj) = action.as_object_mut() {
            obj.insert(
                "agentId".to_string(),
                Value::String(lease.agent_id.clone()),
            );
        }

        let url = format!("{}/api/actions", self.config.observer_url);
        tracing::debug!(
            token_len = lease.token.len(),
            token_prefix = %&lease.token[..lease.token.len().min(12)],
            action = %action,
            "submitting action",
        );
        let resp = self.http
            .post(&url)
            .bearer_auth(&lease.token)
            .json(&action)
            .send()
            .await?;

        if let Err(e) = resp.error_for_status_ref() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow::anyhow!("submit_action failed: {e}: {body}"));
        }

        Ok(serde_json::json!({ "submitted": true }))
    }

    // ── HTTP helpers ───────────────────────────────────────────────────────

    async fn agent_endpoint(&self, endpoint: &str) -> Result<Value> {
        let agent_id = urlencoding::encode(&self.config.agent_id).into_owned();
        self.get_public(&format!("/api/skill/agents/{agent_id}/{endpoint}"))
            .await
    }

    async fn get_public(&self, path: &str) -> Result<Value> {
        let url = format!("{}{}", self.config.observer_url, path);
        self.http
            .get(&url)
            .send()
            .await?
            .error_for_status()
            .context(path.to_string())?
            .json()
            .await
            .context(path.to_string())
    }

    async fn get_authed(&self, path: &str) -> Result<Value> {
        let url = format!("{}{}", self.config.observer_url, path);
        self.http
            .get(&url)
            .bearer_auth(&self.config.api_token)
            .send()
            .await?
            .error_for_status()
            .context(path.to_string())?
            .json()
            .await
            .context(path.to_string())
    }

    async fn post_with_token<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
        token: &str,
    ) -> Result<T> {
        let url = format!("{}{}", self.config.observer_url, path);
        let resp = self.http
            .post(&url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await?;
        if let Err(e) = resp.error_for_status_ref() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow::anyhow!("{path} failed: {e}: {body}"));
        }
        resp.json().await.context(path.to_string())
    }
}
