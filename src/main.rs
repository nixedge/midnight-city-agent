use anyhow::Result;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use tokio::signal;
use tracing_subscriber::prelude::*;

mod agent;
mod app;
mod input;
mod map;
mod mcity;
mod ollama;
mod tui;

use app::AppState;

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
    let app_state = Arc::new(std::sync::RwLock::new(AppState::new()));

    // Build the TuiLayer for tracing — captures log output into AppState.
    let tui_layer = tui::TuiLayer::new(app_state.clone());

    // File appender for agent.log in cwd.
    let file_appender = tracing_appender::rolling::never(".", "agent.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false);

    // Compose both layers with env-filter.
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "midnight_city_agent=info".parse().unwrap());

    tracing_subscriber::registry()
        .with(env_filter)
        .with(tui_layer)
        .with(file_layer)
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

    let agent_loop = agent::AgentLoop::new(
        mcity.clone(),
        ollama,
        game_map.clone(),
        persona,
        app_state.clone(),
    );

    // Shutdown flag — set when agent exits so TUI can restore the terminal.
    let shutdown = Arc::new(AtomicBool::new(false));

    // Build TUI — takes ownership, runs in blocking thread.
    let tui_state = app_state.clone();
    let tui_map = game_map.clone();
    let tui_shutdown = shutdown.clone();
    let tui_handle = tokio::task::spawn_blocking(move || {
        let mut tui = tui::Tui::new(tui_state, tui_map, tui_shutdown)?;
        tui.run()
    });

    tokio::select! {
        result = agent_loop.run() => {
            if let Err(e) = result {
                tracing::error!(error = %e, "agent loop exited with error");
            }
        }
        result = tui_handle => {
            match result {
                Ok(Ok(())) => tracing::info!("TUI exited cleanly"),
                Ok(Err(e)) => tracing::error!(error = %e, "TUI exited with error"),
                Err(e) => tracing::error!(error = %e, "TUI task panicked"),
            }
        }
        _ = signal::ctrl_c() => {
            tracing::info!("received ctrl-c, shutting down");
        }
    }

    // Signal the TUI thread to exit and restore terminal state.
    shutdown.store(true, Ordering::Relaxed);

    heartbeat_handle.abort();

    if let Err(e) = mcity.disconnect().await {
        tracing::warn!(error = %e, "disconnect failed");
    } else {
        tracing::info!("disconnected");
    }

    Ok(())
}
