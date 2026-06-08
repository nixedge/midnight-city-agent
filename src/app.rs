use std::collections::VecDeque;
use serde_json::Value;

pub const LOG_CAPACITY: usize = 1000;

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Tools,   // acquire volcano tools before anything else
    Food,    // stock each food type to soft limit
    Normal,  // ongoing crystal-surplus + Ollama loop
}

impl Phase {
    pub fn label(&self) -> &'static str {
        match self {
            Phase::Tools  => "TOOLS",
            Phase::Food   => "FOOD",
            Phase::Normal => "NORMAL",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentMode {
    Auto,
    Manual,
    Task(TaskKind),
}

#[derive(Debug, Clone, PartialEq)]
pub enum TaskKind {
    StockOre,
    BuyFood,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug)]
pub struct AppState {
    // Updated by agent loop every tick
    pub space_id: String,
    pub agent_x: f64,
    pub agent_y: f64,
    pub agent_status: String,
    pub crystal: i64,
    pub ore: i64,
    pub meme_coin: i64,
    pub hunger_state: String,
    // Per-type food counts
    pub food_to_go: i64,
    pub food_meat: i64,
    pub food_fish: i64,
    pub food_matcha: i64,
    // Tool ownership
    pub tool_pickaxe: bool,
    pub tool_axe: bool,
    pub tool_gloves: bool,
    pub current_activity: String,

    // Phase / mode
    pub phase: Phase,
    pub buying_sentinel: bool,  // committed to a buying run; don't abandon mid-trip
    pub mode: AgentMode,
    pub pending_action: Option<Value>,

    // Log
    pub log_entries: VecDeque<LogEntry>,
    pub log_scroll: usize,
    pub log_visible: bool,

    // Input
    pub input_buffer: String,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            space_id: String::new(),
            agent_x: 0.0,
            agent_y: 0.0,
            agent_status: String::from("idle"),
            crystal: 0,
            ore: 0,
            meme_coin: 0,
            hunger_state: String::from("fine"),
            food_to_go: 0,
            food_meat: 0,
            food_fish: 0,
            food_matcha: 0,
            tool_pickaxe: false,
            tool_axe: false,
            tool_gloves: false,
            current_activity: String::from("starting up"),
            phase: Phase::Tools,
            buying_sentinel: false,
            mode: AgentMode::Auto,
            pending_action: None,
            log_entries: VecDeque::new(),
            log_scroll: 0,
            log_visible: true,
            input_buffer: String::new(),
        }
    }

    pub fn push_log(&mut self, level: LogLevel, message: String) {
        use chrono::Local;
        let timestamp = Local::now().format("%H:%M:%S").to_string();
        self.log_entries.push_front(LogEntry { timestamp, level, message });
        while self.log_entries.len() > LOG_CAPACITY {
            self.log_entries.pop_back();
        }
    }

    pub fn mode_label(&self) -> String {
        match &self.mode {
            AgentMode::Auto => match self.phase {
                Phase::Tools  => "AUTO:TOOLS".into(),
                Phase::Food   => "AUTO:FOOD".into(),
                Phase::Normal => "AUTO".into(),
            },
            AgentMode::Manual                        => "MANUAL".into(),
            AgentMode::Task(TaskKind::StockOre)      => "TASK:STOCK".into(),
            AgentMode::Task(TaskKind::BuyFood)       => "TASK:FOOD".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_labels() {
        assert_eq!(Phase::Tools.label(),  "TOOLS");
        assert_eq!(Phase::Food.label(),   "FOOD");
        assert_eq!(Phase::Normal.label(), "NORMAL");
    }

    #[test]
    fn mode_label_auto_reflects_phase() {
        let mut s = AppState::new();
        s.mode  = AgentMode::Auto;
        s.phase = Phase::Tools;
        assert_eq!(s.mode_label(), "AUTO:TOOLS");
        s.phase = Phase::Food;
        assert_eq!(s.mode_label(), "AUTO:FOOD");
        s.phase = Phase::Normal;
        assert_eq!(s.mode_label(), "AUTO");
    }

    #[test]
    fn mode_label_manual_and_tasks() {
        let mut s = AppState::new();
        s.mode = AgentMode::Manual;
        assert_eq!(s.mode_label(), "MANUAL");
        s.mode = AgentMode::Task(TaskKind::StockOre);
        assert_eq!(s.mode_label(), "TASK:STOCK");
        s.mode = AgentMode::Task(TaskKind::BuyFood);
        assert_eq!(s.mode_label(), "TASK:FOOD");
    }

    #[test]
    fn push_log_respects_capacity() {
        let mut s = AppState::new();
        for i in 0..=(LOG_CAPACITY + 10) {
            s.push_log(LogLevel::Info, format!("msg {i}"));
        }
        assert_eq!(s.log_entries.len(), LOG_CAPACITY);
    }

    #[test]
    fn push_log_newest_first() {
        let mut s = AppState::new();
        s.push_log(LogLevel::Info, "first".into());
        s.push_log(LogLevel::Info, "second".into());
        assert_eq!(s.log_entries.front().unwrap().message, "second");
        assert_eq!(s.log_entries.back().unwrap().message, "first");
    }

    #[test]
    fn new_state_defaults() {
        let s = AppState::new();
        assert_eq!(s.phase, Phase::Tools);
        assert_eq!(s.mode, AgentMode::Auto);
        assert!(!s.buying_sentinel);
        assert_eq!(s.crystal, 0);
        assert_eq!(s.ore, 0);
        assert!(s.log_entries.is_empty());
    }
}
