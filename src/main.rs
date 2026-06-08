use anyhow::Result;
use std::sync::Arc;
use tokio::signal;

mod agent;
mod map;
mod mcity;
mod ollama;

#[derive(Clone, Debug)]
pub struct Config {
    pub observer_url: String,
    pub api_token: String,
    pub agent_id: String,
    pub ollama_url: String,
    pub ollama_model: String,
}

impl Config {
    fn from_env() -> Result<Self> {
        let _ = dotenvy::dotenv();

        Ok(Config {
            observer_url: required_env("MCITY_OBSERVER_URL")?,
            api_token: required_env("MCITY_API_TOKEN")?,
            agent_id: required_env("MCITY_AGENT_ID")?,
            ollama_url: std::env::var("OLLAMA_URL")
                .unwrap_or_else(|_| "http://localhost:11434".to_string()),
            ollama_model: std::env::var("OLLAMA_MODEL")
                .unwrap_or_else(|_| "mistral".to_string()),
        })
    }
}

fn required_env(name: &str) -> Result<String> {
    std::env::var(name)
        .map_err(|_| anyhow::anyhow!("missing required env var: {name}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "midnight_city_agent=info".parse().unwrap()),
        )
        .init();

    let config = Arc::new(Config::from_env()?);
    let mcity = Arc::new(mcity::MidnightCityClient::new(config.clone()));
    let ollama = Arc::new(ollama::OllamaClient::new(config.clone()));

    ollama.pull_model().await?;

    let lease = mcity.connect().await?;
    tracing::info!(agent_id = %lease.agent_id, "connected to Midnight City");

    let (areas_data, merchants_data, persona) = tokio::join!(
        mcity.areas(),
        mcity.merchants(),
        mcity.fetch_persona(),
    );
    let game_map = Arc::new(map::GameMap::build(
        &areas_data.unwrap_or_default(),
        &merchants_data.unwrap_or_default(),
    ));
    tracing::info!(locations = game_map.len(), "game map built");

    if let Some(ref p) = persona {
        tracing::info!(persona = %p, "loaded agent persona");
    } else {
        tracing::info!("no persona found in API — proceeding without");
    }

    let heartbeat_client = mcity.clone();
    let heartbeat_handle = tokio::spawn(async move {
        heartbeat_client.heartbeat_loop().await;
    });

    let agent_loop = agent::AgentLoop::new(mcity.clone(), ollama, game_map, persona);

    tokio::select! {
        result = agent_loop.run() => {
            if let Err(e) = result {
                tracing::error!(error = %e, "agent loop exited with error");
            }
        }
        _ = signal::ctrl_c() => {
            tracing::info!("received ctrl-c, shutting down");
        }
    }

    heartbeat_handle.abort();

    if let Err(e) = mcity.disconnect().await {
        tracing::warn!(error = %e, "disconnect failed");
    } else {
        tracing::info!("disconnected");
    }

    Ok(())
}
