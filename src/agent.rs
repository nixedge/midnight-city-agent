use anyhow::Result;
use serde_json::Value;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::time::{sleep, Duration};

use crate::map::GameMap;
use crate::mcity::MidnightCityClient;
use crate::ollama::{is_model_missing, Message, OllamaClient};

// Crystal economy targets
const CRYSTAL_TARGET: i64 = 1_000;
const CRYSTAL_FLOOR: i64 = 500;
// Only make the round-trip to sell when we have this many ore/log (avoids constant back-and-forth)
const ORE_SELL_BATCH: i64 = 100;
// Food stockpile targets: top up to SOFT when visiting central; never buy above HARD.
const FOOD_SOFT_LIMIT: i64 = 100;
const FOOD_HARD_LIMIT: i64 = 250;
// Crystal reserved after food purchases (much lower than CRYSTAL_FLOOR — food buying
// should work even while still building the surplus).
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

const POST_ACTION_WAIT: Duration = Duration::from_secs(5);
const ERROR_BACKOFF: Duration = Duration::from_secs(5);

pub struct AgentLoop {
    mcity: Arc<MidnightCityClient>,
    ollama: Arc<OllamaClient>,
    map: Arc<GameMap>,
    system_prompt: String,
    // Worksite that failed "no available resource node"; blocked for 2 minutes before retrying.
    blocked_worksite: Mutex<Option<(String, Instant)>>,
    // Set to true once crystal has reached CRYSTAL_TARGET; enables hysteresis so Ollama
    // can run freely above CRYSTAL_FLOOR rather than override firing at every 999-crystal tick.
    crystal_target_reached: AtomicBool,
}

impl AgentLoop {
    pub fn new(mcity: Arc<MidnightCityClient>, ollama: Arc<OllamaClient>, map: Arc<GameMap>, persona: Option<String>) -> Self {
        let persona_section = match persona {
            Some(p) => format!("PERSONALITY:\n{p}\n\n"),
            None    => String::new(),
        };
        let system_prompt = SYSTEM_PROMPT_BASE.replace("{persona_section}", &persona_section);
        Self { mcity, ollama, map, system_prompt, blocked_worksite: Mutex::new(None), crystal_target_reached: AtomicBool::new(false) }
    }

    fn get_blocked_worksite(&self) -> Option<String> {
        let guard = self.blocked_worksite.lock().unwrap();
        guard.as_ref().and_then(|(site, t)| {
            if t.elapsed() < Duration::from_secs(120) { Some(site.clone()) } else { None }
        })
    }

    fn block_worksite(&self, site: &str) {
        *self.blocked_worksite.lock().unwrap() = Some((site.to_string(), Instant::now()));
    }

    fn unblock_worksite(&self) {
        *self.blocked_worksite.lock().unwrap() = None;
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
        // Read events from the previous tick first — this lets us detect failures
        // (e.g., "no available resource node") before deciding the next action.
        match self.mcity.recent_events().await {
            Ok(events) => {
                log_notable_events(&events);
                if let Some(failed) = extract_failed_worksite(&events) {
                    tracing::warn!(failed, "worksite full — blocking for 2 min");
                    self.block_worksite(&failed);
                } else if events_include_successful_engage(&events) {
                    self.unblock_worksite();
                }
            }
            Err(e) => tracing::warn!(error = %e, "could not read recent events"),
        }

        let (world, world_str) = self.gather_world_state().await?;

        log_position(&world);
        log_notable_state(&world);

        // Don't interrupt an in-progress engage or travel — let it run to completion.
        let active_phase = world.pointer("/context/agent/activeAction/phase").and_then(Value::as_str).unwrap_or("");
        let active_kind  = world.pointer("/context/agent/activeAction/kind").and_then(Value::as_str).unwrap_or("");
        let is_busy = (active_kind == "engage" && active_phase == "active")
            || active_phase == "traveling";
        if is_busy {
            tracing::info!(active_kind, active_phase, "agent busy — skipping action submission");
            sleep(POST_ACTION_WAIT).await;
            return Ok(());
        }

        let blocked = self.get_blocked_worksite();

        // Rust-side hunger override: bypass Ollama when starving so the agent
        // always reacts to critical needs regardless of model quality.
        if let Some(action) = hunger_override(&world) {
            tracing::warn!(kind = %action["kind"], "hunger override: forcing food action");
            self.mcity.submit_action(action).await?;
        } else if let Some(action) = crystal_surplus_override(&world, blocked.as_deref(), &self.crystal_target_reached) {
            tracing::info!(kind = %action["kind"], "crystal surplus override: building reserves");
            self.mcity.submit_action(action).await?;
        } else {
            let messages = [
                Message::system(&self.system_prompt),
                Message::user(format!("World state:\n{world_str}")),
            ];

            tracing::debug!("asking Ollama for next action");
            let raw = self.ollama.chat(&messages).await?;
            tracing::info!(response = %raw.trim(), "ollama response");

            let mut action = parse_action(&raw)?;
            patch_action(&mut action, &world);
            tracing::info!(kind = %action["kind"], "submitting action");

            self.mcity.submit_action(action).await?;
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
    let log_qty = world.pointer("/inventory/inventory/log")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if log_qty > 0 {
        tracing::warn!(log_qty, "selling log for crystal (starving)");
        return Some(serde_json::json!({
            "kind": "trade",
            "merchantName": "Central Merchant West",
            "itemId": "log",
            "quantity": log_qty,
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
    if let Some(action) = buy_food_action(world, crystal, total_food(world)) {
        tracing::warn!(crystal, "buying food (starving)");
        return Some(action);
    }

    // Step 5: need more crystal — go earn ore or logs.
    tracing::warn!(crystal, ore, "no crystal for food — heading to worksite");
    Some(earn_crystal_action(world, None, 180_000))
}

/// Build a crystal surplus up to CRYSTAL_TARGET (1000), then let Ollama run freely.
/// Re-engages if crystal drops back below CRYSTAL_FLOOR (500).
///
/// Key behaviours:
/// - Accumulates ORE_SELL_BATCH ore before making the central trip (fewer round-trips)
/// - When hungry, combines the sell trip with a food purchase to avoid extra travel
/// - Uses longer 10-min mining sessions to collect more ore per trip
fn crystal_surplus_override(world: &Value, blocked_worksite: Option<&str>, target_reached: &AtomicBool) -> Option<Value> {
    let crystal = world.pointer("/inventory/inventory/crystal")
        .and_then(Value::as_i64).unwrap_or(0);

    if crystal >= CRYSTAL_TARGET {
        target_reached.store(true, Ordering::Relaxed);
        return None;
    }

    // Hysteresis: once we've hit the target, Ollama runs freely above CRYSTAL_FLOOR.
    if target_reached.load(Ordering::Relaxed) && crystal >= CRYSTAL_FLOOR {
        return None;
    }

    let ore = world.pointer("/inventory/inventory/ore")
        .and_then(Value::as_i64).unwrap_or(0);
    let log = world.pointer("/inventory/inventory/log")
        .and_then(Value::as_i64).unwrap_or(0);
    let meme_coin = world.pointer("/inventory/inventory/meme_coin")
        .and_then(Value::as_i64).unwrap_or(0);
    let hunger_state = world.pointer("/needs/hunger/state")
        .and_then(Value::as_str).unwrap_or("fine");
    let current_space = world.pointer("/context/agent/position/spaceId")
        .and_then(Value::as_str).unwrap_or("");
    let hungry = hunger_state == "hungry";
    let food = total_food(world);

    // Eat food from inventory immediately if hungry — no travel needed.
    if hungry && food > 0 {
        tracing::info!("hungry during surplus grind — eating inventory food");
        return Some(serde_json::json!({"kind": "eat"}));
    }

    let has_sellable = ore > 0 || log > 0 || meme_coin > 0;

    // In central: buy food first (before selling) so we don't waste a sell-trip
    // just to fund a food purchase when we may already have enough crystal.
    // Use FOOD_BUY_RESERVE (not CRYSTAL_FLOOR) so this works while building surplus.
    if current_space == "central" && food < FOOD_SOFT_LIMIT {
        let budget = (crystal - FOOD_BUY_RESERVE).max(0);
        if let Some(action) = buy_food_action(world, budget, food) {
            tracing::info!(crystal, food, "topping up food stockpile");
            return Some(action);
        }
    }

    // Trigger a central trip when: ore/log batch ready, emergency low crystal,
    // hungry with sellable resources, or food is low and we have something to sell.
    // food_low_with_sellable is restricted to out-of-central only — in-central food
    // buying is handled above; the merchants are ~70 units from the worksites so
    // a sell trip is not free even when current_space == "central".
    let big_batch            = ore >= ORE_SELL_BATCH || log >= ORE_SELL_BATCH;
    let emergency            = crystal < 10 && has_sellable;
    let hungry_with_sellable = hungry && has_sellable;
    let food_low_with_sellable = food < FOOD_SOFT_LIMIT && has_sellable && current_space != "central";

    if big_batch || emergency || hungry_with_sellable || food_low_with_sellable {
        if current_space != "central" {
            tracing::info!(crystal, ore, log, hungry, food, "heading to central to sell/restock");
            return Some(serde_json::json!({"kind": "travel_to_district", "districtId": "central"}));
        }
        if ore > 0 {
            tracing::info!(ore, crystal, "selling ore batch");
            return Some(serde_json::json!({
                "kind": "trade", "merchantName": "Central Merchant East",
                "itemId": "ore", "quantity": ore,
            }));
        }
        if log > 0 {
            tracing::info!(log, crystal, "selling log batch");
            return Some(serde_json::json!({
                "kind": "trade", "merchantName": "Central Merchant West",
                "itemId": "log", "quantity": log,
            }));
        }
        if meme_coin > 0 {
            tracing::info!(meme_coin, crystal, "selling meme_coin");
            return Some(serde_json::json!({
                "kind": "trade", "merchantName": "Central Crypto Merchant",
                "itemId": "meme_coin", "quantity": meme_coin,
            }));
        }
    }

    // Go mine — use a longer session to accumulate more ore before the next central trip.
    tracing::info!(crystal, ore, "building crystal surplus — mining");
    Some(earn_crystal_action(world, blocked_worksite, 600_000))
}

/// Navigate to a worksite and mine ore/chop wood.
/// `blocked_worksite`: skip this site if it recently returned "no available resource node".
/// `duration_ms`: how long to engage at the worksite (use 180_000 for emergencies, 600_000 for surplus grind).
fn earn_crystal_action(world: &Value, blocked_worksite: Option<&str>, duration_ms: i64) -> Value {
    let current_space = world.pointer("/context/agent/position/spaceId")
        .and_then(Value::as_str)
        .unwrap_or("");

    let areas = world.pointer("/areas/areas").and_then(Value::as_array);

    // mines-worksite: mine_ore (3 crystal/ore). forest-worksite: chop_wood (1 crystal/log).
    let worksites: &[(&str, &str)] = &[
        ("mines-worksite",  "mine_ore"),
        ("forest-worksite", "chop_wood"),
    ];

    for (site_id, activity) in worksites {
        if blocked_worksite == Some(site_id) {
            // If we're already in the same space as the blocked worksite, waiting here
            // for the node to refresh costs far less than walking to another worksite
            // and back. Only skip to the fallback if we're not already nearby.
            let same_space = areas.map(|arr| arr.iter().any(|a| {
                a["id"].as_str() == Some(site_id)
                    && a["sameSpace"].as_bool().unwrap_or(false)
            })).unwrap_or(false);
            if same_space {
                tracing::info!(site_id, "worksite blocked — waiting in place for node refresh");
                return serde_json::json!({"kind": "move_to", "destination": {"areaId": "central-plaza"}});
            }
            tracing::info!(site_id, "skipping blocked worksite (not nearby)");
            continue;
        }
        // "at site" when:
        //   - area is in the same space (sameSpace=true) AND
        //   - distance is either missing/null (standing on it) or < 15 units
        //     (generous to handle off-center arrival positions)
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
    }

    if current_space != "central" {
        tracing::info!(current_space, "travelling to central to reach worksite");
        return serde_json::json!({"kind": "travel_to_district", "districtId": "central"});
    }

    // All worksites blocked or unavailable — idle in place and let blocks expire.
    tracing::info!("all worksites blocked/unavailable — waiting");
    serde_json::json!({"kind": "move_to", "destination": {"areaId": "central-plaza"}})
}

// ── Event helpers ─────────────────────────────────────────────────────────────

fn extract_failed_worksite(events: &Value) -> Option<String> {
    let arr = events["recentEvents"].as_array()?;
    let latest_tick = arr.first()?.get("tick")?.as_i64()?;
    for ev in arr {
        if ev["tick"].as_i64().unwrap_or(0) < latest_tick { break; }
        let p = &ev["payload"];
        if p["kind"].as_str() == Some("action_failed") {
            let reason = p["reason"].as_str().unwrap_or("");
            if reason.contains("no available resource node") {
                for site in &["mines-worksite", "forest-worksite"] {
                    if reason.contains(site) {
                        return Some(site.to_string());
                    }
                }
            }
        }
    }
    None
}

fn events_include_successful_engage(events: &Value) -> bool {
    let arr = match events["recentEvents"].as_array() {
        Some(a) => a,
        None => return false,
    };
    let latest_tick = arr.first().and_then(|e| e["tick"].as_i64()).unwrap_or(0);
    arr.iter().any(|ev| {
        ev["tick"].as_i64().unwrap_or(0) >= latest_tick
            && ev["payload"]["kind"].as_str() == Some("activity_completed")
    })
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
                let given_name = action["merchantName"].as_str().unwrap_or("").to_string();
                // Prefer the merchant Ollama named; fall back to first affordable outlet.
                let offer = find_affordable_merchant(world, &given_name)
                    .or_else(|| first_affordable_merchant_offer(world));
                if let Some((name, item_id, qty)) = offer {
                    action["merchantName"] = serde_json::json!(name);
                    action["itemId"]       = serde_json::json!(item_id);
                    action["quantity"]     = serde_json::json!(qty);
                    tracing::debug!(%name, %item_id, qty, "patched trade: affordable merchant");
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

/// Buy as much food as possible (up to FOOD_SOFT_LIMIT) within `crystal_budget`.
/// `minQuantity` in merchant data is the crystal price per item; `quantity` in the
/// trade action is that same price multiplied by the number of items we want to buy
/// (i.e. the total crystal to spend). Returns None if already at/above hard limit or
/// budget is insufficient.
fn buy_food_action(world: &Value, crystal_budget: i64, current_food: i64) -> Option<Value> {
    if current_food >= FOOD_HARD_LIMIT { return None; }
    let needed = FOOD_SOFT_LIMIT - current_food;
    if needed <= 0 { return None; }

    let merchants = world.pointer("/merchants/merchants")?.as_array()?;
    let (name, item_id, price) = merchants.iter()
        .filter(|m| m["source"].as_str() == Some("outlet"))
        .filter_map(|m| {
            let t = m.get("trade")?;
            let name  = t["merchantName"].as_str()?.to_string();
            let item  = t["itemId"].as_str()?.to_string();
            let price = t["minQuantity"].as_i64().unwrap_or(999);
            if price > 0 && price <= crystal_budget { Some((name, item, price)) } else { None }
        })
        .min_by_key(|(_, _, p)| *p)?;

    let max_affordable = crystal_budget / price;
    let buy_count = needed.min(max_affordable).max(1);
    let quantity  = buy_count * price; // total crystal to spend

    tracing::info!(crystal_budget, current_food, buy_count, %name, "buying food");
    Some(serde_json::json!({
        "kind": "trade",
        "merchantName": name,
        "itemId": item_id,
        "quantity": quantity,
    }))
}

/// Returns offer for a named merchant if it's affordable (≤ 25 crystal).
fn find_affordable_merchant(world: &Value, name: &str) -> Option<(String, String, i64)> {
    if name.is_empty() { return None; }
    let merchants = world.pointer("/merchants/merchants")?.as_array()?;
    merchants.iter()
        .filter(|m| m["source"].as_str() == Some("outlet"))
        .filter(|m| m["trade"]["minQuantity"].as_i64().unwrap_or(999) <= 25)
        .find(|m| m["trade"]["merchantName"].as_str()
            .map(|n| n.to_lowercase().contains(&name.to_lowercase()))
            .unwrap_or(false))
        .and_then(|m| {
            let t = m.get("trade")?;
            Some((t["merchantName"].as_str()?.to_string(),
                  t["itemId"].as_str()?.to_string(),
                  t["minQuantity"].as_i64().unwrap_or(1)))
        })
}

/// Returns the first affordable outlet (≤ 25 crystal) — never returns expensive items.
fn first_affordable_merchant_offer(world: &Value) -> Option<(String, String, i64)> {
    let merchants = world.pointer("/merchants/merchants")?.as_array()?;
    merchants.iter()
        .filter(|m| m["source"].as_str() == Some("outlet"))
        .filter(|m| m["trade"]["minQuantity"].as_i64().unwrap_or(999) <= 25)
        .find_map(|m| {
            let t = m.get("trade")?;
            Some((t["merchantName"].as_str()?.to_string(),
                  t["itemId"].as_str()?.to_string(),
                  t["minQuantity"].as_i64().unwrap_or(1)))
        })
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
