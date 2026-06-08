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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AgentMode, TaskKind};

    fn action_kind(cmd: &str) -> String {
        match parse_command(cmd) {
            Some(Command::GameAction(v)) => v["kind"].as_str().unwrap_or("").to_string(),
            _ => String::new(),
        }
    }

    fn is_mode(cmd: &str, expected: &AgentMode) -> bool {
        matches!(parse_command(cmd), Some(Command::SetMode(ref m)) if m == expected)
    }

    #[test]
    fn empty_input_returns_none() {
        assert!(parse_command("").is_none());
        assert!(parse_command("   ").is_none());
    }

    #[test]
    fn mode_commands() {
        assert!(is_mode("auto",       &AgentMode::Auto));
        assert!(is_mode("manual",     &AgentMode::Manual));
        assert!(is_mode("task stock", &AgentMode::Task(TaskKind::StockOre)));
        assert!(is_mode("task ore",   &AgentMode::Task(TaskKind::StockOre)));
        assert!(is_mode("task food",  &AgentMode::Task(TaskKind::BuyFood)));
    }

    #[test]
    fn navigation_commands() {
        assert_eq!(action_kind("go central"), "travel_to_district");
        assert_eq!(action_kind("go mines"),   "move_to");
        assert_eq!(action_kind("go mine"),    "move_to");
    }

    #[test]
    fn action_commands() {
        assert_eq!(action_kind("eat"),      "eat");
        assert_eq!(action_kind("mine"),     "engage");
        assert_eq!(action_kind("work"),     "engage");
        assert_eq!(action_kind("sell ore"), "trade");
        assert_eq!(action_kind("sell meme"),"trade");
        assert_eq!(action_kind("exit"),     "exit_building");
    }

    #[test]
    fn enter_building() {
        match parse_command("enter my-building") {
            Some(Command::GameAction(v)) => {
                assert_eq!(v["kind"], "enter_building");
                assert_eq!(v["buildingId"], "my-building");
            }
            _ => panic!("expected GameAction"),
        }
    }

    #[test]
    fn say_and_shout() {
        match parse_command("say hello world") {
            Some(Command::GameAction(v)) => {
                assert_eq!(v["kind"], "shout_message");
                assert_eq!(v["text"], "hello world");
            }
            _ => panic!("expected GameAction"),
        }
        assert_eq!(action_kind("shout hello"), "shout_message");
    }

    #[test]
    fn raw_json_passthrough() {
        let json = r#"{"kind":"eat"}"#;
        match parse_command(json) {
            Some(Command::GameAction(v)) => assert_eq!(v["kind"], "eat"),
            _ => panic!("expected GameAction from raw JSON"),
        }
    }

    #[test]
    fn invalid_json_returns_unknown() {
        match parse_command("{bad json}") {
            Some(Command::Unknown(_)) => {}
            _ => panic!("expected Unknown for invalid JSON"),
        }
    }

    #[test]
    fn unrecognised_command_returns_unknown() {
        match parse_command("dance") {
            Some(Command::Unknown(s)) => assert_eq!(s, "dance"),
            _ => panic!("expected Unknown"),
        }
    }
}
