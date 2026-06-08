use serde_json::Value;

pub enum Command {
    GameAction(Value),
    SetMode(crate::app::AgentMode),
    Unknown(String),
}

pub fn parse_command(input: &str) -> Option<Command> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }

    // Raw JSON passthrough
    if s.starts_with('{') {
        match serde_json::from_str::<Value>(s) {
            Ok(v) => return Some(Command::GameAction(v)),
            Err(_) => return Some(Command::Unknown(format!("invalid JSON: {s}"))),
        }
    }

    let lower = s.to_lowercase();
    let parts: Vec<&str> = s.splitn(2, ' ').collect();
    let cmd = lower.as_str();

    // Mode switching
    if cmd == "auto" {
        return Some(Command::SetMode(crate::app::AgentMode::Auto));
    }
    if cmd == "manual" {
        return Some(Command::SetMode(crate::app::AgentMode::Manual));
    }
    if cmd == "task stock" || cmd == "task ore" {
        return Some(Command::SetMode(crate::app::AgentMode::Task(
            crate::app::TaskKind::StockOre,
        )));
    }
    if cmd == "task food" {
        return Some(Command::SetMode(crate::app::AgentMode::Task(
            crate::app::TaskKind::BuyFood,
        )));
    }

    // Navigation / movement
    if cmd == "go central" {
        return Some(Command::GameAction(serde_json::json!({
            "kind": "travel_to_district",
            "districtId": "central"
        })));
    }
    if cmd == "go mines" || cmd == "go mine" {
        return Some(Command::GameAction(serde_json::json!({
            "kind": "move_to",
            "destination": {"areaId": "mines-worksite"}
        })));
    }

    // Actions
    if cmd == "eat" {
        return Some(Command::GameAction(serde_json::json!({ "kind": "eat" })));
    }
    if cmd == "mine" || cmd == "work" {
        return Some(Command::GameAction(serde_json::json!({
            "kind": "engage",
            "location": {"areaId": "mines-worksite"},
            "activity": "mine_ore",
            "durationMs": 600000
        })));
    }
    if cmd == "sell ore" {
        return Some(Command::GameAction(serde_json::json!({
            "kind": "trade",
            "merchantName": "Central Merchant East",
            "itemId": "ore",
            "quantity": 1
        })));
    }
    if cmd == "sell meme" {
        return Some(Command::GameAction(serde_json::json!({
            "kind": "trade",
            "merchantName": "Central Crypto Merchant",
            "itemId": "meme_coin",
            "quantity": 1
        })));
    }
    if cmd == "exit" {
        return Some(Command::GameAction(serde_json::json!({ "kind": "exit_building" })));
    }

    // enter <id>
    if let Some(rest) = lower.strip_prefix("enter ") {
        let building_id = rest.trim();
        if !building_id.is_empty() {
            return Some(Command::GameAction(serde_json::json!({
                "kind": "enter_building",
                "buildingId": building_id
            })));
        }
    }

    // say <text> / shout <text>
    if parts.len() == 2 && (parts[0].to_lowercase() == "say" || parts[0].to_lowercase() == "shout") {
        let text = parts[1];
        return Some(Command::GameAction(serde_json::json!({
            "kind": "shout_message",
            "text": text
        })));
    }

    Some(Command::Unknown(s.to_string()))
}
