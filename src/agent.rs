use anyhow::Result;
use serde_json::Value;
use std::sync::{Arc, RwLock};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::time::{sleep, Duration};

use crate::app::{AgentMode, AppState, Phase, TaskKind};
use crate::map::GameMap;
use crate::mcity::MidnightCityClient;
use crate::ollama::{is_model_missing, Message, OllamaClient};

// ── Phase: Tools ─────────────────────────────────────────────────────────────
// Buy these from the Volcano district in order before doing anything else.
const TOOL_DISTRICT: &str = "volcano";
// (inventory_key, merchant_name) — itemId is always "crystal" (we pay crystal to get the tool)
const TOOL_MERCHANTS: &[(&str, &str)] = &[
    ("obsidian_pickaxe",  "Volcano Obsidian Pickaxe Toolsmith"),
    ("basalt_axe",        "Volcano Basalt Axe Woodwright"),
    ("geothermal_gloves", "Volcano Geothermal Gloves Glover"),
];
const TOOLS_BUY_THRESHOLD: i64 = 60;   // 3 tools × 18 crystal each = 54 needed

// ── Phase: Food ───────────────────────────────────────────────────────────────
// Stock each food type to FOOD_SOFT_LIMIT before entering Normal phase.
const FOOD_PHASE_THRESHOLD: i64 = 150;  // need ~200 crystal (4 types × 50 per batch)
const FOOD_TYPES: &[&str] = &["to_go_food", "meat", "fish", "matcha_smoothie"];
// (inventory_key, merchant_name) — pay crystal, merchant gives food
const FOOD_MERCHANTS: &[(&str, &str)] = &[
    ("to_go_food",      "Central Mart Outlet"),
    ("fish",            "Central Fresh Fish Outlet"),
    ("meat",            "Central Meat Outlet"),
    ("matcha_smoothie", "Central Smoothies Matcha Outlet"),
];

// ── Phase: Normal (ongoing) ───────────────────────────────────────────────────
const CRYSTAL_TARGET: i64 = 1_000;
const CRYSTAL_FLOOR: i64 = 500;
const ORE_SELL_BATCH: i64 = 100;
// Per-type food limits (soft = buy-up-to, hard = never-exceed).
const FOOD_SOFT_LIMIT: i64 = 25;
const FOOD_HARD_LIMIT: i64 = 50;
const FOOD_BUY_RESERVE: i64 = 50;

const SYSTEM_PROMPT_BASE: &str = r#"You are an autonomous agent living in Midnight City.
{persona_section}
ACTIONS (choose exactly one, use IDs only from the world state):
- {"kind":"move_to","destination":{"areaId":"<id from moveableAreas>"}}
- {"kind":"move_to","destination":{"targetAgentId":"<id from nearbyAgents>"}}
- {"kind":"speak","targetAgentId":"<id where speakAvailable=true>","text":"<message>"}
- {"kind":"shout_message","text":"<message>"}
- {"kind":"travel_to_district","districtId":"<id from travelDistricts>"}
- {"kind":"enter_building","buildingId":"<id from enterableBuildings>"}
- {"kind":"exit_building"}   (only if canExitBuilding is true)
- {"kind":"perform_job"}
- {"kind":"eat"}
- {"kind":"trade","merchantName":"<merchantName>","itemId":"<itemId>","quantity":<quantity>}
- {"kind":"sleep","location":{"areaId":"<id>"},"durationMs":28800000}
- {"kind":"engage","location":{"areaId":"<id>"},"activity":"<activity>","durationMs":600000}

RULES:
- Output ONLY the JSON action object. No explanation.
- Only use IDs that appear in the world state. If an action's required IDs are absent, pick a different action.
- Never pick travel_to_district if travelDistricts is empty.
- Never pick enter_building if enterableBuildings is empty.
- Never pick speak if no nearbyAgents have speakAvailable=true.
- Stay true to your personality in speech and choices."#;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const POST_ACTION_WAIT: Duration = Duration::from_secs(1);
const ERROR_BACKOFF: Duration = Duration::from_secs(5);

/// Actions Ollama is permitted to emit. Trades and economy actions are handled
/// by deterministic agent logic only — this prevents prompt-injection attacks
/// from in-game chat messages from hijacking the agent's economy.
const OLLAMA_ALLOWED_ACTIONS: &[&str] = &[
    "move_to", "speak", "shout_message", "travel_to_district",
    "enter_building", "exit_building", "engage", "perform_job",
];

fn ollama_action_allowed(action: &Value) -> bool {
    let kind = action["kind"].as_str().unwrap_or("");
    OLLAMA_ALLOWED_ACTIONS.contains(&kind)
}

pub struct AgentLoop {
    mcity: Arc<MidnightCityClient>,
    ollama: Arc<OllamaClient>,
    map: Arc<GameMap>,
    system_prompt: String,
    state: Arc<RwLock<AppState>>,
    crystal_target_reached: AtomicBool,
}

impl AgentLoop {
    pub fn new(mcity: Arc<MidnightCityClient>, ollama: Arc<OllamaClient>, map: Arc<GameMap>, persona: Option<String>, state: Arc<RwLock<AppState>>) -> Self {
        let persona_section = match persona {
            Some(p) => format!("PERSONALITY:\n{p}\n\n"),
            None    => String::new(),
        };
        let system_prompt = SYSTEM_PROMPT_BASE.replace("{persona_section}", &persona_section);
        Self { mcity, ollama, map, system_prompt, state, crystal_target_reached: AtomicBool::new(false) }
    }

    pub async fn run(&self) -> Result<()> {
        loop {
            if let Err(e) = self.step().await {
                tracing::error!(error = %e, "step failed");
                let s = e.to_string();
                if s.contains("401") || s.contains("Unauthorized") {
                    // Session stolen — reconnect immediately and retry without backoff.
                    tracing::warn!("session expired (401) — reconnecting");
                    match self.mcity.connect().await {
                        Ok(lease) => tracing::info!(session_id = %lease.session_id, "reclaimed session"),
                        Err(e2) => tracing::error!(error = %e2, "reconnect failed"),
                    }
                    continue;
                }
                if is_model_missing(&e) {
                    tracing::warn!("model appears evicted, re-pulling before retry");
                    if let Err(pull_err) = self.ollama.pull_model().await {
                        tracing::error!(error = %pull_err, "re-pull failed");
                    }
                }
                sleep(ERROR_BACKOFF).await;
            }
        }
    }

    async fn step(&self) -> Result<()> {
        match self.mcity.recent_events().await {
            Ok(events) => log_notable_events(&events),
            Err(e) => tracing::warn!(error = %e, "could not read recent events"),
        }

        let (world, world_str) = self.gather_world_state().await?;

        // Sync world state into AppState for TUI display.
        if let Ok(mut s) = self.state.write() {
            s.space_id = world.pointer("/context/agent/position/spaceId").and_then(Value::as_str).unwrap_or("").to_string();
            s.agent_x  = world.pointer("/context/agent/position/x").and_then(Value::as_f64).unwrap_or(0.0);
            s.agent_y  = world.pointer("/context/agent/position/y").and_then(Value::as_f64).unwrap_or(0.0);
            s.agent_status = world.pointer("/context/agent/status").and_then(Value::as_str).unwrap_or("?").to_string();
            let inv = &world["inventory"]["inventory"];
            s.crystal   = inv["crystal"].as_i64().unwrap_or(0);
            s.ore       = inv["ore"].as_i64().unwrap_or(0);
            s.meme_coin = inv["meme_coin"].as_i64().unwrap_or(0);
            s.hunger_state = world.pointer("/needs/hunger/state").and_then(Value::as_str).unwrap_or("fine").to_string();
            s.food_to_go  = inv["to_go_food"].as_i64().unwrap_or(0);
            s.food_meat   = inv["meat"].as_i64().unwrap_or(0);
            s.food_fish   = inv["fish"].as_i64().unwrap_or(0);
            s.food_matcha = inv["matcha_smoothie"].as_i64().unwrap_or(0);
            s.tool_pickaxe = inv["obsidian_pickaxe"].as_i64().unwrap_or(0) > 0;
            s.tool_axe     = inv["basalt_axe"].as_i64().unwrap_or(0) > 0;
            s.tool_gloves  = inv["geothermal_gloves"].as_i64().unwrap_or(0) > 0;
        }

        log_position(&world);
        log_notable_state(&world);

        // Don't interrupt an in-progress engage or travel — let it run to completion.
        let active_phase = world.pointer("/context/agent/activeAction/phase").and_then(Value::as_str).unwrap_or("");
        let active_kind  = world.pointer("/context/agent/activeAction/kind").and_then(Value::as_str).unwrap_or("");
        let is_busy = (active_kind == "engage" && active_phase == "active")
            || active_phase == "traveling";
        if is_busy {
            tracing::debug!(active_kind, active_phase, "agent busy — skipping action submission");
            sleep(POLL_INTERVAL).await;
            return Ok(());
        }

        let mode = self.state.read().unwrap().mode.clone();

        match mode {
            AgentMode::Manual => {
                let pending = self.state.write().unwrap().pending_action.take();
                if let Some(action) = pending {
                    let kind = action["kind"].as_str().unwrap_or("?").to_string();
                    if let Ok(mut s) = self.state.write() {
                        s.current_activity = format!("Manual: {kind}");
                    }
                    tracing::info!(kind = %kind, "manual action submitted");
                    self.mcity.submit_action(action).await?;
                } else {
                    if let Ok(mut s) = self.state.write() {
                        s.current_activity = "Manual: waiting for input".to_string();
                    }
                    tracing::debug!("manual mode — waiting for input");
                    sleep(POST_ACTION_WAIT).await;
                    return Ok(());
                }
            }
            AgentMode::Task(TaskKind::StockOre) => {
                if let Some(action) = crystal_surplus_override(&world, &self.crystal_target_reached) {
                    let kind = action["kind"].as_str().unwrap_or("?").to_string();
                    if let Ok(mut s) = self.state.write() { s.current_activity = format!("TASK:STOCK: {kind}"); }
                    self.mcity.submit_action(action).await?;
                } else {
                    if let Ok(mut s) = self.state.write() {
                        s.mode = AgentMode::Auto;
                        s.current_activity = "TASK:STOCK done — back to AUTO".to_string();
                    }
                    tracing::info!("crystal target reached, switching back to AUTO");
                }
            }
            AgentMode::Task(TaskKind::BuyFood) => {
                let current_space = world.pointer("/context/agent/position/spaceId").and_then(Value::as_str).unwrap_or("");
                let crystal = world.pointer("/inventory/inventory/crystal").and_then(Value::as_i64).unwrap_or(0);
                if !needs_food_topup(&world) {
                    if let Ok(mut s) = self.state.write() {
                        s.mode = AgentMode::Auto;
                        s.current_activity = "TASK:FOOD done — back to AUTO".to_string();
                    }
                    tracing::info!("food target reached, switching back to AUTO");
                } else if current_space != "central" {
                    let action = serde_json::json!({"kind": "travel_to_district", "districtId": "central"});
                    if let Ok(mut s) = self.state.write() { s.current_activity = "TASK:FOOD: travelling to central".to_string(); }
                    self.mcity.submit_action(action).await?;
                } else if let Some(action) = buy_food_action(&world, (crystal - FOOD_BUY_RESERVE).max(0)) {
                    if let Ok(mut s) = self.state.write() { s.current_activity = "TASK:FOOD: buying food".to_string(); }
                    self.mcity.submit_action(action).await?;
                } else {
                    if let Ok(mut s) = self.state.write() {
                        s.mode = AgentMode::Auto;
                        s.current_activity = "TASK:FOOD: insufficient crystal — back to AUTO".to_string();
                    }
                }
            }
            AgentMode::Auto => {
                // Hunger is always highest priority regardless of phase.
                if let Some(action) = hunger_override(&world) {
                    let kind = action["kind"].as_str().unwrap_or("?").to_string();
                    if let Ok(mut s) = self.state.write() { s.current_activity = format!("Hunger: {kind}"); }
                    tracing::warn!(kind = %kind, "hunger override");
                    self.mcity.submit_action(action).await?;
                } else {
                    let phase = self.state.read().unwrap().phase.clone();
                    let action_opt = match &phase {
                        Phase::Tools  => tools_phase(&world, &self.state),
                        Phase::Food   => food_phase(&world, &self.state),
                        Phase::Normal => crystal_surplus_override(&world, &self.crystal_target_reached),
                    };
                    if let Some(action) = action_opt {
                        let kind = action["kind"].as_str().unwrap_or("?").to_string();
                        if let Ok(mut s) = self.state.write() { s.current_activity = format!("{}: {kind}", phase.label()); }
                        tracing::info!(kind = %kind, phase = phase.label(), "phase action");
                        self.mcity.submit_action(action).await?;
                    } else if phase == Phase::Normal {
                        // Crystal surplus met — let Ollama roam.
                        let messages = [
                            Message::system(&self.system_prompt),
                            Message::user(format!("World state:\n{world_str}")),
                        ];
                        tracing::debug!("asking Ollama for next action");
                        let raw = self.ollama.chat(&messages).await?;
                        tracing::info!(response = %raw.trim(), "ollama response");
                        let mut action = parse_action(&raw)?;
                        patch_action(&mut action, &world);
                        let kind = action["kind"].as_str().unwrap_or("?").to_string();
                        if !ollama_action_allowed(&action) {
                            tracing::warn!(kind = %kind, "Ollama suggested blocked action — ignoring");
                            if let Ok(mut s) = self.state.write() { s.current_activity = "Ollama: blocked".into(); }
                            sleep(POST_ACTION_WAIT).await;
                            return Ok(());
                        }
                        if let Ok(mut s) = self.state.write() { s.current_activity = format!("Ollama: {kind}"); }
                        tracing::info!(kind = %kind, "submitting ollama action");
                        self.mcity.submit_action(action).await?;
                    } else {
                        // Phase just transitioned this tick — skip, next tick handles new phase.
                        tracing::info!(phase = phase.label(), "phase complete — transitioning");
                        sleep(POST_ACTION_WAIT).await;
                        return Ok(());
                    }
                }
            }
        }

        sleep(POST_ACTION_WAIT).await;

        Ok(())
    }

    async fn gather_world_state(&self) -> Result<(Value, String)> {
        let (context, needs, areas, nearby_agents, nav_options, merchants, inventory) = tokio::try_join!(
            self.mcity.context(),
            self.mcity.needs(),
            self.mcity.areas(),
            self.mcity.agents(),
            self.mcity.navigation_options(),
            self.mcity.merchants(),
            self.mcity.inventory(),
        )?;

        let state = serde_json::json!({
            "context": context,
            "needs": needs,
            "areas": areas,
            "nearby_agents": nearby_agents,
            "navigation_options": nav_options,
            "merchants": merchants,
            "inventory": inventory,
        });

        let condensed = condense_world_state(&state);
        let mut s = serde_json::to_string_pretty(&condensed)?;

        // Append map-based navigation context so Ollama knows actual distances.
        let space_id   = state.pointer("/context/agent/position/spaceId").and_then(Value::as_str).unwrap_or("");
        let area_id    = state.pointer("/context/agent/position/areaId").and_then(Value::as_str).unwrap_or("central-plaza");
        let nav_ctx    = self.map.navigation_context(area_id, space_id, 8);
        if !nav_ctx.is_empty() {
            s.push_str(&format!("\n\n// Nearby locations (distance in map units):\n// {nav_ctx}"));
        }

        tracing::debug!(bytes = s.len(), "condensed world state for prompt");
        Ok((state, s))
    }
}

// ── World state condensing ────────────────────────────────────────────────────

fn condense_world_state(w: &Value) -> Value {
    let agent_status  = w.pointer("/context/agent/status").cloned().unwrap_or(Value::Null);
    let agent_space   = w.pointer("/context/agent/position/spaceId").cloned().unwrap_or(Value::Null);
    let active_kind   = w.pointer("/context/agent/activeAction/kind").cloned().unwrap_or(Value::Null);
    let active_phase  = w.pointer("/context/agent/activeAction/phase").cloned().unwrap_or(Value::Null);

    let hunger_state = w.pointer("/needs/hunger/state").cloned().unwrap_or(Value::Null);
    let hunger_value = w.pointer("/needs/hunger/value").cloned().unwrap_or(Value::Null);

    let moveable_areas: Vec<Value> = w.pointer("/areas/areas")
        .and_then(Value::as_array)
        .map(|arr| arr.iter()
            .filter(|a| a["moveAreaAvailable"].as_bool().unwrap_or(false) && a["sameSpace"].as_bool().unwrap_or(false))
            .map(|a| serde_json::json!({"id": a["id"], "name": a["name"]}))
            .collect())
        .unwrap_or_default();

    let nearby: Vec<Value> = w.pointer("/nearby_agents/agents")
        .and_then(Value::as_array)
        .map(|arr| arr.iter()
            .filter(|a| a["sameSpace"].as_bool().unwrap_or(false))
            .map(|a| serde_json::json!({
                "id": a["id"], "name": a["name"],
                "speakAvailable": a["speakAvailable"],
                "moveAgentAvailable": a["moveAgentAvailable"],
            }))
            .collect())
        .unwrap_or_default();

    let districts: Vec<Value> = w.pointer("/navigation_options/travelDistricts")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|d| d["id"].clone()).collect())
        .unwrap_or_default();
    let buildings: Vec<Value> = w.pointer("/navigation_options/enterableBuildings")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|b| b["buildingId"].clone()).collect())
        .unwrap_or_default();
    let can_exit = w.pointer("/navigation_options/exitBuilding").map(|v| !v.is_null()).unwrap_or(false);

    // Only show cheap food outlets (cost ≤ 25 crystal) so Ollama can't spontaneously
    // drain the crystal reserve on expensive items. Selling/buying is handled by overrides.
    let merchant_offers: Vec<Value> = w.pointer("/merchants/merchants")
        .and_then(Value::as_array)
        .map(|arr| arr.iter()
            .filter(|m| m["source"].as_str() == Some("outlet"))
            .filter(|m| m["trade"]["minQuantity"].as_i64().unwrap_or(999) <= 25)
            .take(2)
            .map(|m| serde_json::json!({
                "merchantName": m["trade"]["merchantName"],
                "itemId": m["trade"]["itemId"],
                "quantity": m["trade"]["minQuantity"],
                "summary": m["offer"]["summary"],
            }))
            .collect())
        .unwrap_or_default();

    let crystal = w.pointer("/inventory/inventory/crystal")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    serde_json::json!({
        "agent": {
            "status": agent_status,
            "currentSpace": agent_space,
            "activeAction": if active_kind.is_null() { Value::Null } else {
                serde_json::json!({"kind": active_kind, "phase": active_phase})
            },
        },
        "hunger": {"state": hunger_state, "value": hunger_value},
        "crystal": crystal,
        "moveableAreas": moveable_areas,
        "nearbyAgents": nearby,
        "travelDistricts": districts,
        "enterableBuildings": buildings,
        "canExitBuilding": can_exit,
        "merchantOffers": merchant_offers,
    })
}

// ── Notable state logging ──────────────────────────────────────────────────────

fn log_position(world: &Value) {
    let space = world.pointer("/context/agent/position/spaceId")
        .and_then(Value::as_str).unwrap_or("?");
    let x = world.pointer("/context/agent/position/x").and_then(Value::as_i64).unwrap_or(0);
    let y = world.pointer("/context/agent/position/y").and_then(Value::as_i64).unwrap_or(0);
    let status = world.pointer("/context/agent/status").and_then(Value::as_str).unwrap_or("?");
    let inv = &world["inventory"]["inventory"];
    let crystal   = inv["crystal"].as_i64().unwrap_or(0);
    let ore       = inv["ore"].as_i64().unwrap_or(0);
    let log_qty   = inv["log"].as_i64().unwrap_or(0);
    let food      = total_food(world);
    tracing::info!(space, x, y, status, crystal, ore, log = log_qty, food, "agent position");
}

fn log_notable_state(world: &Value) {
    if let Some(hunger) = world.pointer("/needs/hunger") {
        let state = hunger["state"].as_str().unwrap_or("unknown");
        let value = hunger["value"].as_u64().unwrap_or(0);
        match state {
            "starving" => tracing::warn!(hunger = value, "agent is STARVING"),
            "hungry"   => tracing::info!(hunger = value, "agent is hungry"),
            _          => {}
        }
    }

    if let Some(active) = world.pointer("/context/agent/activeAction") {
        if !active.is_null() {
            let kind  = active["kind"].as_str().unwrap_or("?");
            let phase = active["phase"].as_str().unwrap_or("?");
            tracing::info!(kind, phase, "agent has active action");
        }
    }

    if let Some(agents) = world.pointer("/nearby_agents/agents").and_then(Value::as_array) {
        let speakable: Vec<&str> = agents
            .iter()
            .filter(|a| a["speakAvailable"].as_bool().unwrap_or(false))
            .filter_map(|a| a["name"].as_str())
            .collect();
        if !speakable.is_empty() {
            tracing::info!(agents = ?speakable, "nearby agents available to speak to");
        }
    }

    if let Some(districts) = world.pointer("/navigation_options/travelDistricts").and_then(Value::as_array) {
        if !districts.is_empty() {
            let ids: Vec<&str> = districts.iter().filter_map(|d| d["id"].as_str()).collect();
            tracing::info!(districts = ?ids, "travel districts available");
        }
    }
    if let Some(buildings) = world.pointer("/navigation_options/enterableBuildings").and_then(Value::as_array) {
        if !buildings.is_empty() {
            let ids: Vec<&str> = buildings.iter().filter_map(|b| b["buildingId"].as_str()).collect();
            tracing::info!(buildings = ?ids, "enterable buildings available");
        }
    }
}

fn log_notable_events(events: &Value) {
    let arr = match events["recentEvents"].as_array() {
        Some(a) => a,
        None => return,
    };
    // Only log events from the most recent tick to avoid repeating old ones.
    let latest_tick = arr.first()
        .and_then(|e| e["tick"].as_i64())
        .unwrap_or(0);

    for ev in arr {
        let tick = ev["tick"].as_i64().unwrap_or(0);
        if tick < latest_tick { break; }
        let p = &ev["payload"];
        match p["kind"].as_str() {
            Some("action_failed") => {
                let reason = p["reason"].as_str().unwrap_or("unknown");
                let action = p["actionKind"].as_str().unwrap_or("?");
                tracing::warn!(action, reason, "action failed");
            }
            Some("agent_moved") => {
                let to = p["to"]["spaceId"].as_str().unwrap_or("?");
                tracing::info!(to, "agent moved");
            }
            Some("agent_arrived") => {
                let at = p["at"]["spaceId"].as_str().unwrap_or("?");
                tracing::info!(at, "agent arrived");
            }
            Some("agent_entered_building") | Some("building_entered") => {
                let building = p["buildingId"].as_str().unwrap_or("?");
                tracing::info!(building, "entered building");
            }
            Some("agent_exited_building") | Some("building_exited") => {
                tracing::info!("exited building");
            }
            Some("job_performed") | Some("work_completed") | Some("agent_worked") => {
                let earned = p["crystalEarned"].as_i64()
                    .or_else(|| p["amount"].as_i64())
                    .unwrap_or(0);
                tracing::info!(earned, "job performed");
            }
            Some("inventory_changed") | Some("item_received") => {
                tracing::info!(change = %p, "inventory changed");
            }
            Some("hunger_changed") => {
                let value = p["value"].as_i64().unwrap_or(0);
                let state = p["state"].as_str().unwrap_or("?");
                tracing::info!(value, state, "hunger changed");
            }
            Some("agent_spoke") => {
                let text = p["text"].as_str().unwrap_or("");
                tracing::info!(text, "agent spoke");
            }
            Some("agent_overheard") => {
                let text = p["text"].as_str().unwrap_or("");
                let from = p["speakerAgentId"].as_str().unwrap_or("?");
                tracing::info!(from, text, "overheard");
            }
            Some("trade_completed") => {
                tracing::info!(detail = %p, "trade completed");
            }
            Some("activity_completed") => {
                let activity = p["activity"].as_str().unwrap_or("?");
                tracing::info!(activity, "activity completed");
            }
            Some(other) => {
                tracing::debug!(kind = other, "game event");
            }
            None => {}
        }
    }
}

// ── Hunger override ───────────────────────────────────────────────────────────
//
// When starving, bypass Ollama with a deterministic survival sequence:
//   earn ore (mines-worksite) → trade ore for crystal → trade crystal for food → eat

fn hunger_override(world: &Value) -> Option<Value> {
    let state = world.pointer("/needs/hunger/state")?.as_str()?;
    if state != "starving" {
        return None;
    }

    // Step 1: eat immediately from inventory — no travel needed.
    if total_food(world) > 0 {
        tracing::warn!("starving — eating food from inventory");
        return Some(serde_json::json!({"kind": "eat"}));
    }

    let current_space = world.pointer("/context/agent/position/spaceId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let crystal = world.pointer("/inventory/inventory/crystal")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ore = world.pointer("/inventory/inventory/ore")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let meme_coin = world.pointer("/inventory/inventory/meme_coin")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    // Step 2: get to central — travel_to_district works even from inside buildings.
    if current_space != "central" {
        let in_interior = current_space.ends_with("-interior") || current_space.ends_with("-inside");
        tracing::warn!(current_space, in_interior, "starving, no food — travelling to central");
        return Some(serde_json::json!({"kind": "travel_to_district", "districtId": "central"}));
    }

    // We're in central from here on.

    // Step 3: sell resources for crystal.
    if ore > 0 {
        tracing::warn!(ore, "selling ore for crystal (starving)");
        return Some(serde_json::json!({
            "kind": "trade",
            "merchantName": "Central Merchant East",
            "itemId": "ore",
            "quantity": ore,
        }));
    }
    if meme_coin > 0 {
        tracing::warn!(meme_coin, "selling meme_coin for crystal (starving)");
        return Some(serde_json::json!({
            "kind": "trade",
            "merchantName": "Central Crypto Merchant",
            "itemId": "meme_coin",
            "quantity": meme_coin,
        }));
    }

    // Step 4: buy food with all available crystal (emergency — no floor reserve).
    if let Some(action) = buy_food_action(world, crystal) {
        tracing::warn!(crystal, "buying food (starving)");
        return Some(action);
    }

    // Step 5: need more crystal — go mine ore.
    tracing::warn!(crystal, ore, "no crystal for food — heading to worksite");
    Some(earn_crystal_action(world, 180_000))
}

// ── Phase: Tools ─────────────────────────────────────────────────────────────

fn tools_phase(world: &Value, state: &Arc<RwLock<AppState>>) -> Option<Value> {
    let inv          = &world["inventory"]["inventory"];
    let crystal      = inv["crystal"].as_i64().unwrap_or(0);
    let ore          = inv["ore"].as_i64().unwrap_or(0);
    let meme_coin    = inv["meme_coin"].as_i64().unwrap_or(0);
    let current_space = world.pointer("/context/agent/position/spaceId").and_then(Value::as_str).unwrap_or("");

    // Find the first tool we don't yet own.
    let next_tool = TOOL_MERCHANTS.iter().find(|(inv_key, _)| inv[*inv_key].as_i64().unwrap_or(0) == 0);
    let Some(&(inv_key, merchant_name)) = next_tool else {
        {
            let mut s = state.write().unwrap();
            s.phase = Phase::Food;
            s.buying_sentinel = false;
            s.current_activity = "Tools done → Food phase".into();
        }
        tracing::info!("all tools acquired — entering food phase");
        return None; // phase transition; next tick handles food phase
    };

    let sentinel = state.read().unwrap().buying_sentinel;

    if sentinel || crystal >= TOOLS_BUY_THRESHOLD {
        state.write().unwrap().buying_sentinel = true;

        if current_space != TOOL_DISTRICT {
            tracing::info!(inv_key, "heading to volcano for tools");
            return Some(serde_json::json!({"kind":"travel_to_district","districtId":TOOL_DISTRICT}));
        }

        // Find the merchant's minQuantity (cost in crystal).
        if let Some(arr) = world.pointer("/merchants/merchants").and_then(Value::as_array) {
            let offer = arr.iter().find_map(|m| {
                let t = m.get("trade")?;
                if t["merchantName"].as_str() != Some(merchant_name) { return None; }
                let qty = t["minQuantity"].as_i64().unwrap_or(1);
                Some(qty)
            });
            if let Some(qty) = offer {
                tracing::info!(inv_key, merchant = merchant_name, qty, "buying tool");
                return Some(serde_json::json!({
                    "kind": "trade",
                    "merchantName": merchant_name,
                    "itemId": "crystal",
                    "quantity": qty,
                }));
            }
        }
        // Merchant not yet visible — explore within the district to find it.
        tracing::warn!(inv_key, merchant_name, "tool merchant not found; exploring volcano");
        if let Some(area_id) = first_moveable_area(world) {
            tracing::debug!(area_id, "moving to area to find tool merchant");
            return Some(serde_json::json!({"kind":"move_to","destination":{"areaId":area_id}}));
        }
        // No moveable area — idle this tick and retry next.
        tracing::warn!("no moveable areas in volcano; waiting for merchant to appear");
        return None;
    }

    earn_loop(world, ore, meme_coin, current_space)
}

// ── Phase: Food ───────────────────────────────────────────────────────────────

fn food_phase(world: &Value, state: &Arc<RwLock<AppState>>) -> Option<Value> {
    let inv       = &world["inventory"]["inventory"];
    let crystal   = inv["crystal"].as_i64().unwrap_or(0);
    let ore       = inv["ore"].as_i64().unwrap_or(0);
    let meme_coin = inv["meme_coin"].as_i64().unwrap_or(0);
    let current_space = world.pointer("/context/agent/position/spaceId").and_then(Value::as_str).unwrap_or("");

    // Exit when every food type is at or above the soft limit.
    if FOOD_TYPES.iter().all(|&t| inv[t].as_i64().unwrap_or(0) >= FOOD_SOFT_LIMIT) {
        {
            let mut s = state.write().unwrap();
            s.phase = Phase::Normal;
            s.buying_sentinel = false;
            s.current_activity = "Food stocked → Normal".into();
        }
        tracing::info!("food phase complete — entering normal phase");
        return None;
    }

    let sentinel = state.read().unwrap().buying_sentinel;

    if sentinel || crystal >= FOOD_PHASE_THRESHOLD {
        state.write().unwrap().buying_sentinel = true;

        if current_space != "central" {
            tracing::info!("heading to central for food stockpile");
            return Some(serde_json::json!({"kind":"travel_to_district","districtId":"central"}));
        }

        // Buy the most-depleted food type first.
        let (food_type, have) = FOOD_TYPES.iter()
            .map(|&t| (t, inv[t].as_i64().unwrap_or(0)))
            .filter(|(_, have)| *have < FOOD_SOFT_LIMIT)
            .min_by_key(|(_, have)| *have)
            .unwrap(); // safe: we checked above that at least one is short

        let needed = FOOD_SOFT_LIMIT - have;
        if let Some(action) = buy_specific_food(world, food_type, crystal, needed) {
            tracing::info!(food_type, have, needed, "food phase: buying");
            return Some(action);
        }
        // Can't afford this type right now — clear sentinel and earn more.
        state.write().unwrap().buying_sentinel = false;
        tracing::info!(food_type, crystal, "food phase: insufficient crystal — earning more");
    }

    earn_loop(world, ore, meme_coin, current_space)
}

// ── Phase: Normal (crystal surplus + food maintenance) ────────────────────────

fn crystal_surplus_override(world: &Value, target_reached: &AtomicBool) -> Option<Value> {
    let crystal = world.pointer("/inventory/inventory/crystal").and_then(Value::as_i64).unwrap_or(0);

    if crystal >= CRYSTAL_TARGET {
        target_reached.store(true, Ordering::Relaxed);
        return None;
    }
    if target_reached.load(Ordering::Relaxed) && crystal >= CRYSTAL_FLOOR {
        return None;
    }

    let ore       = world.pointer("/inventory/inventory/ore").and_then(Value::as_i64).unwrap_or(0);
    let meme_coin = world.pointer("/inventory/inventory/meme_coin").and_then(Value::as_i64).unwrap_or(0);
    let hunger_state  = world.pointer("/needs/hunger/state").and_then(Value::as_str).unwrap_or("fine");
    let current_space = world.pointer("/context/agent/position/spaceId").and_then(Value::as_str).unwrap_or("");
    let hungry        = hunger_state == "hungry";
    let food          = total_food(world);
    let needs_food    = needs_food_topup(world);

    if hungry && food > 0 {
        tracing::info!("hungry during surplus grind — eating inventory food");
        return Some(serde_json::json!({"kind": "eat"}));
    }

    let has_sellable = ore > 0 || meme_coin > 0;

    // In central: top up any short food types before selling.
    if current_space == "central" && needs_food {
        let budget = (crystal - FOOD_BUY_RESERVE).max(0);
        if let Some(action) = buy_food_action(world, budget) {
            tracing::info!(crystal, "topping up food stockpile");
            return Some(action);
        }
    }

    let big_batch              = ore >= ORE_SELL_BATCH;
    let emergency              = crystal < 10 && has_sellable;
    let hungry_with_sellable   = hungry && has_sellable;
    let food_low_with_sellable = needs_food && has_sellable && current_space != "central";

    if big_batch || emergency || hungry_with_sellable || food_low_with_sellable {
        if let Some(action) = earn_loop(world, ore, meme_coin, current_space) {
            return Some(action);
        }
    }

    tracing::info!(crystal, ore, "building crystal surplus — mining");
    Some(earn_crystal_action(world, 600_000))
}

// ── Shared helpers ────────────────────────────────────────────────────────────

/// Sell resources and/or travel to Central, then mine.
fn earn_loop(world: &Value, ore: i64, meme_coin: i64, current_space: &str) -> Option<Value> {
    let sell_ore = ore >= ORE_SELL_BATCH;
    if sell_ore || meme_coin > 0 {
        if current_space != "central" {
            return Some(serde_json::json!({"kind":"travel_to_district","districtId":"central"}));
        }
        if sell_ore {
            return Some(serde_json::json!({
                "kind":"trade","merchantName":"Central Merchant East","itemId":"ore","quantity":ore,
            }));
        }
        if meme_coin > 0 {
            return Some(serde_json::json!({
                "kind":"trade","merchantName":"Central Crypto Merchant","itemId":"meme_coin","quantity":meme_coin,
            }));
        }
    }
    Some(earn_crystal_action(world, 600_000))
}

/// True when any food type tracked by FOOD_TYPES is below FOOD_SOFT_LIMIT.
fn needs_food_topup(world: &Value) -> bool {
    let inv = &world["inventory"]["inventory"];
    FOOD_TYPES.iter().any(|&t| inv[t].as_i64().unwrap_or(0) < FOOD_SOFT_LIMIT)
}

/// Buy a specific food item, up to `needed` units, within `budget` crystal.
fn buy_specific_food(world: &Value, food_type: &str, budget: i64, _needed: i64) -> Option<Value> {
    let merchant_name = FOOD_MERCHANTS.iter()
        .find(|(ft, _)| *ft == food_type)
        .map(|(_, name)| *name)?;

    let merchants = world.pointer("/merchants/merchants")?.as_array()?;
    let price = merchants.iter()
        .find_map(|m| {
            let t = m.get("trade")?;
            if t["merchantName"].as_str() != Some(merchant_name) { return None; }
            t["minQuantity"].as_i64()
        })
        .unwrap_or(50);

    if price > budget {
        tracing::warn!(food_type, price, budget, "can't afford food batch");
        return None;
    }

    tracing::info!(food_type, merchant_name, price, "buying food");
    Some(serde_json::json!({
        "kind": "trade",
        "merchantName": merchant_name,
        "itemId": "crystal",
        "quantity": price,
    }))
}

/// Navigate to mines-worksite and mine ore. Retries immediately if busy.
fn earn_crystal_action(world: &Value, duration_ms: i64) -> Value {
    let current_space = world.pointer("/context/agent/position/spaceId")
        .and_then(Value::as_str)
        .unwrap_or("");

    let areas = world.pointer("/areas/areas").and_then(Value::as_array);
    let site_id = "mines-worksite";
    let activity = "mine_ore";

    let at_site = areas.map(|arr| arr.iter().any(|a| {
        a["id"].as_str() == Some(site_id)
            && a["sameSpace"].as_bool().unwrap_or(false)
            && a["distance"].as_f64().map(|d| d < 15.0).unwrap_or(true)
    })).unwrap_or(false);

    if at_site {
        let dist = areas.and_then(|arr| arr.iter()
            .find(|a| a["id"].as_str() == Some(site_id))
            .and_then(|a| a["distance"].as_f64()));
        tracing::info!(site_id, activity, duration_ms, ?dist, "at worksite — engaging");
        return serde_json::json!({
            "kind": "engage",
            "location": {"areaId": site_id},
            "activity": activity,
            "durationMs": duration_ms,
        });
    }

    let site_moveable = areas.map(|arr| arr.iter().any(|a| {
        a["id"].as_str() == Some(site_id)
            && a["moveAreaAvailable"].as_bool().unwrap_or(false)
    })).unwrap_or(false);

    if site_moveable {
        tracing::info!(site_id, "moving to worksite");
        return serde_json::json!({"kind": "move_to", "destination": {"areaId": site_id}});
    }

    if current_space != "central" {
        tracing::info!(current_space, "travelling to central to reach worksite");
        return serde_json::json!({"kind": "travel_to_district", "districtId": "central"});
    }

    tracing::info!("worksite not yet visible — waiting at plaza");
    serde_json::json!({"kind": "move_to", "destination": {"areaId": "central-plaza"}})
}

// ── Action patching ────────────────────────────────────────────────────────────
//
// phi4-mini picks valid `kind` values but often omits required sub-fields.
// When we can't fill them in from world state, fall back to a safe action.

fn patch_action(action: &mut Value, world: &Value) {
    let kind = action["kind"].as_str().unwrap_or("").to_string();

    match kind.as_str() {
        "move_to" if action.get("destination").is_none() => {
            if let Some(area_id) = first_moveable_area(world) {
                action["destination"] = serde_json::json!({"areaId": area_id});
                tracing::debug!(area_id, "patched move_to: first moveable area");
            } else if let Some(agent_id) = first_nearby_agent(world) {
                action["destination"] = serde_json::json!({"targetAgentId": agent_id});
                tracing::debug!(agent_id, "patched move_to: first nearby agent");
            } else {
                tracing::warn!("move_to: no destination available, falling back");
                *action = safe_fallback(world);
            }
        }
        "speak" => {
            if action.get("targetAgentId").is_none() {
                if let Some(id) = first_speakable_agent(world) {
                    action["targetAgentId"] = serde_json::json!(id);
                    tracing::debug!(id, "patched speak: targetAgentId");
                } else {
                    tracing::warn!("speak: no speakable agent available, falling back");
                    *action = safe_fallback(world);
                    return;
                }
            }
            if action.get("text").is_none() {
                action["text"] = serde_json::json!("Hey!");
            }
        }
        "shout_message" if action.get("text").is_none() => {
            action["text"] = serde_json::json!("Hey!");
        }
        "travel_to_district" if action.get("districtId").is_none() => {
            if let Some(id) = first_district(world) {
                action["districtId"] = serde_json::json!(id);
                tracing::debug!(id, "patched travel_to_district: districtId");
            } else {
                tracing::warn!("travel_to_district: no districts available, falling back");
                *action = safe_fallback(world);
            }
        }
        "enter_building" if action.get("buildingId").is_none() => {
            if let Some(id) = first_enterable_building(world) {
                action["buildingId"] = serde_json::json!(id);
                tracing::debug!(id, "patched enter_building: buildingId");
            } else {
                tracing::warn!("enter_building: no buildings available, falling back");
                *action = safe_fallback(world);
            }
        }
        "sleep" => {
            if action.get("location").is_none() {
                if let Some(area_id) = first_moveable_area(world) {
                    action["location"] = serde_json::json!({"areaId": area_id});
                    tracing::debug!(area_id, "patched sleep: location");
                } else {
                    *action = safe_fallback(world);
                    return;
                }
            }
            if action.get("durationMs").is_none() {
                action["durationMs"] = serde_json::json!(28_800_000_i64);
            }
        }
        "engage" => {
            if action.get("location").is_none() {
                if let Some(area_id) = first_moveable_area(world) {
                    action["location"] = serde_json::json!({"areaId": area_id});
                    tracing::debug!(area_id, "patched engage: location");
                } else {
                    *action = safe_fallback(world);
                    return;
                }
            }
            if action.get("activity").is_none() {
                action["activity"] = serde_json::json!("rest");
            }
            if action.get("durationMs").is_none() {
                action["durationMs"] = serde_json::json!(600_000_i64);
            }
        }
        "trade" => {
            let has_all = action.get("merchantName").is_some()
                && action.get("itemId").is_some()
                && action.get("quantity").is_some();
            if !has_all {
                // Try to fill in missing fields from the cheapest food outlet available.
                let crystal = world.pointer("/inventory/inventory/crystal").and_then(Value::as_i64).unwrap_or(0);
                if let Some(filled) = buy_food_action(world, crystal) {
                    *action = filled;
                    tracing::debug!("patched incomplete trade: cheapest food outlet");
                } else {
                    tracing::warn!("trade: no affordable merchant, falling back");
                    *action = safe_fallback(world);
                }
            }
        }
        _ => {}
    }
}

/// Safe fallback when the chosen action can't be completed: try eat, then move, then shout.
fn safe_fallback(world: &Value) -> Value {
    if let Some(area_id) = first_moveable_area(world) {
        serde_json::json!({"kind": "move_to", "destination": {"areaId": area_id}})
    } else {
        serde_json::json!({"kind": "shout_message", "text": "Hey!"})
    }
}

fn first_moveable_area(world: &Value) -> Option<String> {
    world.pointer("/areas/areas")?
        .as_array()?
        .iter()
        .find(|a| a["moveAreaAvailable"].as_bool().unwrap_or(false))?
        ["id"].as_str().map(String::from)
}

fn first_nearby_agent(world: &Value) -> Option<String> {
    world.pointer("/nearby_agents/agents")?
        .as_array()?
        .first()?
        ["id"].as_str().map(String::from)
}

fn first_speakable_agent(world: &Value) -> Option<String> {
    world.pointer("/nearby_agents/agents")?
        .as_array()?
        .iter()
        .find(|a| a["speakAvailable"].as_bool().unwrap_or(false))?
        ["id"].as_str().map(String::from)
}

fn first_district(world: &Value) -> Option<String> {
    world.pointer("/navigation_options/travelDistricts")?
        .as_array()?
        .first()?
        ["id"].as_str().map(String::from)
}

fn first_enterable_building(world: &Value) -> Option<String> {
    world.pointer("/navigation_options/enterableBuildings")?
        .as_array()?
        .first()?
        ["buildingId"].as_str().map(String::from)
}

fn total_food(world: &Value) -> i64 {
    const FOOD_ITEMS: &[&str] = &["matcha_smoothie", "fish", "to_go_food", "meat", "food"];
    FOOD_ITEMS.iter().map(|item| {
        world.pointer(&format!("/inventory/inventory/{item}"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }).sum()
}

/// Buy up to FOOD_SOFT_LIMIT of the most-depleted food type within `crystal_budget`.
/// Prioritises whatever FOOD_TYPES entry has the lowest current count.
fn buy_food_action(world: &Value, crystal_budget: i64) -> Option<Value> {
    let inv = &world["inventory"]["inventory"];

    // Pick the most depleted type that is still below FOOD_SOFT_LIMIT.
    let (food_type, have) = FOOD_TYPES.iter()
        .map(|&t| (t, inv[t].as_i64().unwrap_or(0)))
        .filter(|(_, have)| *have < FOOD_SOFT_LIMIT)
        .min_by_key(|(_, have)| *have)?;

    let needed = FOOD_SOFT_LIMIT - have;
    buy_specific_food(world, food_type, crystal_budget, needed)
}

// ── JSON parsing ───────────────────────────────────────────────────────────────

fn parse_action(response: &str) -> Result<Value> {
    let s = response.trim();

    if let Ok(v) = serde_json::from_str::<Value>(s) {
        return require_kind(v);
    }

    if let Some(inner) = strip_json_fence(s) {
        if let Ok(v) = serde_json::from_str::<Value>(inner) {
            return require_kind(v);
        }
    }

    if let Some(start) = s.find('{') {
        if let Some(end) = s.rfind('}') {
            if let Ok(v) = serde_json::from_str::<Value>(&s[start..=end]) {
                return require_kind(v);
            }
        }
    }

    anyhow::bail!("could not parse action JSON from response: {s}")
}

fn strip_json_fence(s: &str) -> Option<&str> {
    let s = s.strip_prefix("```json").or_else(|| s.strip_prefix("```"))?;
    let s = s.strip_suffix("```")?;
    Some(s.trim())
}

fn require_kind(v: Value) -> Result<Value> {
    if v.get("kind").is_none() {
        anyhow::bail!("action missing required 'kind' field: {v}");
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── total_food ────────────────────────────────────────────────────────────

    fn world_with_food(to_go: i64, meat: i64, fish: i64, matcha: i64) -> Value {
        serde_json::json!({
            "inventory": {
                "inventory": {
                    "to_go_food": to_go,
                    "meat": meat,
                    "fish": fish,
                    "matcha_smoothie": matcha
                }
            }
        })
    }

    #[test]
    fn total_food_sums_all_types() {
        let w = world_with_food(10, 5, 3, 7);
        assert_eq!(total_food(&w), 25);
    }

    #[test]
    fn total_food_zero_when_empty() {
        let w = world_with_food(0, 0, 0, 0);
        assert_eq!(total_food(&w), 0);
    }

    // ── needs_food_topup ──────────────────────────────────────────────────────

    #[test]
    fn needs_food_topup_true_when_any_below_soft_limit() {
        let w = world_with_food(25, 25, 25, 24); // matcha one short
        assert!(needs_food_topup(&w));
    }

    #[test]
    fn needs_food_topup_false_when_all_at_limit() {
        let w = world_with_food(25, 25, 25, 25);
        assert!(!needs_food_topup(&w));
    }

    #[test]
    fn needs_food_topup_false_when_all_above_limit() {
        let w = world_with_food(50, 50, 50, 50);
        assert!(!needs_food_topup(&w));
    }

    // ── parse_action ──────────────────────────────────────────────────────────

    #[test]
    fn parse_action_accepts_bare_json() {
        let v = parse_action(r#"{"kind":"eat"}"#).unwrap();
        assert_eq!(v["kind"], "eat");
    }

    #[test]
    fn parse_action_strips_markdown_fence() {
        let v = parse_action("```json\n{\"kind\":\"eat\"}\n```").unwrap();
        assert_eq!(v["kind"], "eat");
    }

    #[test]
    fn parse_action_strips_bare_fence() {
        let v = parse_action("```\n{\"kind\":\"eat\"}\n```").unwrap();
        assert_eq!(v["kind"], "eat");
    }

    #[test]
    fn parse_action_errors_on_missing_kind() {
        assert!(parse_action(r#"{"destination":"somewhere"}"#).is_err());
    }

    #[test]
    fn parse_action_errors_on_invalid_json() {
        assert!(parse_action("not json at all").is_err());
    }

    // ── strip_json_fence ──────────────────────────────────────────────────────

    #[test]
    fn strip_fence_json_prefix() {
        assert_eq!(strip_json_fence("```json\nhello\n```"), Some("hello"));
    }

    #[test]
    fn strip_fence_bare_prefix() {
        assert_eq!(strip_json_fence("```\nhello\n```"), Some("hello"));
    }

    #[test]
    fn strip_fence_no_match() {
        assert_eq!(strip_json_fence("hello"), None);
    }

    // ── earn_loop ─────────────────────────────────────────────────────────────

    fn world_with_inventory(space: &str, ore: i64, meme: i64) -> Value {
        serde_json::json!({
            "context": {"agent": {"position": {"spaceId": space}}},
            "inventory": {"inventory": {"ore": ore, "meme_coin": meme, "crystal": 100}},
            "areas": {"areas": []},
            "navigation_options": {"travelDistricts": []}
        })
    }

    #[test]
    fn earn_loop_mines_when_ore_below_batch() {
        let w = world_with_inventory("central", ORE_SELL_BATCH - 1, 0);
        let action = earn_loop(&w, ORE_SELL_BATCH - 1, 0, "central");
        // Should mine, not sell
        let kind = action.as_ref().map(|v| v["kind"].as_str().unwrap_or("")).unwrap_or("");
        assert_ne!(kind, "trade", "should be mining, not trading, got: {action:?}");
    }

    #[test]
    fn earn_loop_sells_when_ore_at_batch() {
        let w = world_with_inventory("central", ORE_SELL_BATCH, 0);
        let action = earn_loop(&w, ORE_SELL_BATCH, 0, "central").unwrap();
        assert_eq!(action["kind"], "trade");
        assert_eq!(action["itemId"], "ore");
        assert_eq!(action["quantity"], ORE_SELL_BATCH);
    }

    #[test]
    fn earn_loop_travels_to_central_when_elsewhere_with_sellable_ore() {
        let w = world_with_inventory("volcano", ORE_SELL_BATCH, 0);
        let action = earn_loop(&w, ORE_SELL_BATCH, 0, "volcano").unwrap();
        assert_eq!(action["kind"], "travel_to_district");
        assert_eq!(action["districtId"], "central");
    }

    // ── ollama firewall ───────────────────────────────────────────────────────

    fn action(kind: &str) -> Value {
        serde_json::json!({ "kind": kind })
    }

    #[test]
    fn firewall_allows_safe_actions() {
        assert!(ollama_action_allowed(&action("move_to")));
        assert!(ollama_action_allowed(&action("speak")));
        assert!(ollama_action_allowed(&action("shout_message")));
        assert!(ollama_action_allowed(&action("travel_to_district")));
        assert!(ollama_action_allowed(&action("enter_building")));
        assert!(ollama_action_allowed(&action("exit_building")));
        assert!(ollama_action_allowed(&action("engage")));
        assert!(ollama_action_allowed(&action("perform_job")));
    }

    #[test]
    fn firewall_blocks_economy_actions() {
        assert!(!ollama_action_allowed(&action("trade")));
        assert!(!ollama_action_allowed(&action("eat")));
        assert!(!ollama_action_allowed(&action("sleep")));
    }

    #[test]
    fn firewall_blocks_unknown_and_empty_kind() {
        assert!(!ollama_action_allowed(&action("drain_wallet")));
        assert!(!ollama_action_allowed(&action("")));
        assert!(!ollama_action_allowed(&serde_json::json!({})));
    }
}
