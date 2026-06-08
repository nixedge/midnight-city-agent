use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
};
use std::{
    io,
    sync::{Arc, RwLock, atomic::{AtomicBool, Ordering}},
    time::Duration,
};
use tracing::field::{Field, Visit};

use crate::app::{AgentMode, AppState, LogLevel};
use crate::input::{Command, parse_command};
use crate::map::{GameMap, Location, LocationKind};

// ── TuiLayer: tracing subscriber layer ────────────────────────────────────────

pub struct TuiLayer {
    state: Arc<RwLock<AppState>>,
}

impl TuiLayer {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }
}

struct StringVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl StringVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: Vec::new(),
        }
    }

    fn build_message(&self) -> String {
        if self.fields.is_empty() {
            return self.message.clone();
        }
        let extras: Vec<String> = self
            .fields
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        format!("{} {}", self.message, extras.join(" "))
    }
}

impl Visit for StringVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let name = field.name();
        let val = format!("{:?}", value);
        if name == "message" {
            self.message = val.trim_matches('"').to_string();
        } else {
            self.fields.push((name.to_string(), val.trim_matches('"').to_string()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let name = field.name();
        if name == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push((name.to_string(), value.to_string()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TuiLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let level = match *event.metadata().level() {
            tracing::Level::ERROR => LogLevel::Error,
            tracing::Level::WARN => LogLevel::Warn,
            tracing::Level::INFO => LogLevel::Info,
            _ => LogLevel::Debug,
        };

        let mut visitor = StringVisitor::new();
        event.record(&mut visitor);
        let message = visitor.build_message();

        // Don't hold lock during tracing operations — acquire briefly just to push.
        if let Ok(mut s) = self.state.write() {
            s.push_log(level, message);
        }
    }
}

// ── Tui struct ─────────────────────────────────────────────────────────────────

pub struct Tui {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    state: Arc<RwLock<AppState>>,
    map: Arc<GameMap>,
    shutdown: Arc<AtomicBool>,
}

impl Tui {
    pub fn new(state: Arc<RwLock<AppState>>, map: Arc<GameMap>, shutdown: Arc<AtomicBool>) -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal, state, map, shutdown })
    }

    /// Blocking run loop — call from tokio::task::spawn_blocking.
    pub fn run(&mut self) -> Result<()> {
        loop {
            if self.shutdown.load(Ordering::Relaxed) {
                return Ok(());
            }

            // Render frame
            {
                let state = self.state.read().unwrap();
                let map = self.map.clone();
                self.terminal.draw(|f| render(f, &state, &map))?;
            }

            // Poll for key events (100ms timeout so we redraw ~10fps)
            if event::poll(Duration::from_millis(100))? {
                if let Event::Key(key) = event::read()? {
                    let should_quit = {
                        let mut state = self.state.write().unwrap();
                        handle_key(key.code, key.modifiers, &mut state)
                    };
                    if should_quit {
                        return Ok(());
                    }
                }
            }
        }
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

// ── Key handling ──────────────────────────────────────────────────────────────

/// Returns true if the TUI should quit.
fn handle_key(code: KeyCode, modifiers: KeyModifiers, state: &mut AppState) -> bool {
    match code {
        KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
            return true;
        }
        KeyCode::Char('q') if state.input_buffer.is_empty() => {
            return true;
        }
        KeyCode::Char('l') | KeyCode::Char('L') if state.input_buffer.is_empty() => {
            state.log_visible = !state.log_visible;
        }
        KeyCode::PageUp => {
            state.log_scroll = state.log_scroll.saturating_add(10);
        }
        KeyCode::PageDown => {
            state.log_scroll = state.log_scroll.saturating_sub(10);
        }
        KeyCode::Enter => {
            let input = state.input_buffer.trim().to_string();
            state.input_buffer.clear();
            if !input.is_empty() {
                if let Some(cmd) = parse_command(&input) {
                    execute_command(cmd, state);
                }
            }
        }
        KeyCode::Backspace => {
            state.input_buffer.pop();
        }
        KeyCode::Esc => {
            state.input_buffer.clear();
            if state.mode == AgentMode::Manual {
                state.mode = AgentMode::Auto;
                state.push_log(LogLevel::Info, "switched to AUTO mode".to_string());
            }
        }
        KeyCode::Char(c) => {
            state.input_buffer.push(c);
        }
        _ => {}
    }
    false
}

fn execute_command(cmd: Command, state: &mut AppState) {
    match cmd {
        Command::SetMode(m) => {
            let label = match &m {
                AgentMode::Auto => "AUTO",
                AgentMode::Manual => "MANUAL",
                AgentMode::Task(crate::app::TaskKind::StockOre) => "TASK:STOCK",
                AgentMode::Task(crate::app::TaskKind::BuyFood) => "TASK:FOOD",
            };
            state.push_log(LogLevel::Info, format!("mode set to {label}"));
            state.mode = m;
        }
        Command::GameAction(v) => {
            if state.mode == AgentMode::Manual {
                state.push_log(
                    LogLevel::Info,
                    format!("queued: {}", v["kind"].as_str().unwrap_or("?")),
                );
                state.pending_action = Some(v);
            } else {
                let kind = v["kind"].as_str().unwrap_or("?").to_string();
                state.push_log(
                    LogLevel::Info,
                    format!("switched to MANUAL, queued: {kind}"),
                );
                state.mode = AgentMode::Manual;
                state.pending_action = Some(v);
            }
        }
        Command::Unknown(s) => {
            state.push_log(LogLevel::Warn, format!("unknown command: {s}"));
        }
    }
}

// ── Rendering ─────────────────────────────────────────────────────────────────

fn render(f: &mut Frame, state: &AppState, map: &GameMap) {
    let log_height: u16 = if state.log_visible { 10 } else { 0 };

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(10),               // top area
            Constraint::Length(log_height),    // log area
            Constraint::Length(3),             // input area
        ])
        .split(f.area());

    let top_area = vertical[0];
    let log_area = vertical[1];
    let input_area = vertical[2];

    // Split top area: map (60%) and status (40%)
    let top_split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(top_area);

    let map_area = top_split[0];
    let status_area = top_split[1];

    render_map(f, map_area, state, map);
    render_status(f, status_area, state);

    if state.log_visible && log_height > 0 {
        render_log(f, log_area, state);
    }

    render_input(f, input_area, state);
}

fn render_map(f: &mut Frame, area: Rect, state: &AppState, map: &GameMap) {
    use ratatui::widgets::canvas::Canvas;

    let agent_x = state.agent_x;
    // Negate y: game coords have y increasing downward; Canvas has y increasing upward.
    let agent_y = -state.agent_y;

    // Filter to current space so labels don't bleed across districts.
    // If space_id is unknown yet, show everything.
    let current_space = &state.space_id;
    let locs: Vec<(f64, f64, Color, String)> = map
        .locations()
        .filter(|loc| current_space.is_empty() || loc.space_id == *current_space)
        .map(|loc| {
            let (color, label) = map_label(loc);
            (loc.x, -loc.y, color, label)
        })
        .collect();

    // Auto-fit bounds to the visible locations + agent, then add 20% padding.
    let (x_bounds, y_bounds) = if locs.is_empty() {
        ([-200.0_f64, 200.0], [-200.0_f64, 200.0])
    } else {
        let xs = locs.iter().map(|(x, _, _, _)| *x).chain([agent_x]);
        let ys = locs.iter().map(|(_, y, _, _)| *y).chain([agent_y]);
        let (x_min, x_max) = xs.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let (y_min, y_max) = ys.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let xp = (x_max - x_min) * 0.2 + 30.0;
        let yp = (y_max - y_min) * 0.2 + 30.0;
        ([x_min - xp, x_max + xp], [y_min - yp, y_max + yp])
    };

    let title = if current_space.is_empty() {
        format!(" MAP ({:.0},{:.0}) ", state.agent_x, state.agent_y)
    } else {
        format!(" MAP: {} ({:.0},{:.0}) ", current_space, state.agent_x, state.agent_y)
    };

    let canvas = Canvas::default()
        .block(Block::default().title(title).borders(Borders::ALL))
        .x_bounds(x_bounds)
        .y_bounds(y_bounds)
        .paint(move |ctx| {
            for (x, y, color, label) in &locs {
                ctx.print(*x, *y, Line::from(Span::styled(label.clone(), Style::default().fg(*color))));
            }
            ctx.print(
                agent_x,
                agent_y,
                Line::from(Span::styled(
                    "◉ YOU",
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                )),
            );
        });

    f.render_widget(canvas, area);
}

fn map_label(loc: &Location) -> (Color, String) {
    match &loc.kind {
        LocationKind::Area { area_kind } => {
            let (icon, color) = match area_kind.as_str() {
                "worksite"    => ("⛏ ", Color::Yellow),
                "plaza"       => ("⊕ ", Color::White),
                "residential" => ("⌂ ", Color::Green),
                "commercial"  => ("☰ ", Color::Cyan),
                _             => ("· ", Color::DarkGray),
            };
            (color, format!("{icon}{}", cap_name(&loc.name, 14)))
        }
        LocationKind::Merchant { .. } => {
            (Color::Green, format!("$ {}", cap_name(&loc.name, 12)))
        }
    }
}

/// Truncate at a character boundary so we don't split multi-byte chars.
fn cap_name(name: &str, max_chars: usize) -> &str {
    let mut end = 0;
    let mut count = 0;
    for c in name.chars() {
        if count >= max_chars { break; }
        end += c.len_utf8();
        count += 1;
    }
    &name[..end]
}

fn render_status(f: &mut Frame, area: Rect, state: &AppState) {
    let soft_limit = 25_i64;

    let food_line = |label: &'static str, count: i64| -> Line<'static> {
        let bar_color = if count >= soft_limit { Color::Green } else if count > 0 { Color::Yellow } else { Color::Red };
        Line::from(vec![
            Span::styled(format!("  {label:<8}"), Style::default().fg(Color::White)),
            Span::styled(format!("{count:>3}/{soft_limit}"), Style::default().fg(bar_color)),
        ])
    };

    let tool_line = |icon: &'static str, name: &'static str, owned: bool| -> Line<'static> {
        let (mark, color) = if owned { ("✓", Color::Green) } else { ("✗", Color::DarkGray) };
        Line::from(vec![
            Span::styled(format!("  {icon} {name:<14}"), Style::default().fg(if owned { Color::White } else { Color::DarkGray })),
            Span::styled(mark, Style::default().fg(color).add_modifier(Modifier::BOLD)),
        ])
    };

    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            format!("MODE: {}", state.mode_label()),
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            format!("Space: {}", if state.space_id.is_empty() { "?" } else { &state.space_id }),
            Style::default().fg(Color::White),
        )),
        Line::from(""),
        // Resources
        Line::from(vec![
            Span::styled("💎 Crystal  ", Style::default().fg(Color::Cyan)),
            Span::styled(state.crystal.to_string(), Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled("⛏  Ore      ", Style::default().fg(Color::Yellow)),
            Span::styled(state.ore.to_string(), Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled("🪙 Meme     ", Style::default().fg(Color::Magenta)),
            Span::styled(state.meme_coin.to_string(), Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled("❤  Hunger   ", Style::default().fg(Color::Red)),
            Span::styled(state.hunger_state.clone(), Style::default().fg(hunger_color(&state.hunger_state))),
        ]),
        Line::from(""),
        // Food
        Line::from(Span::styled("── FOOD ─────────────", Style::default().fg(Color::DarkGray))),
        food_line("🥡 to_go", state.food_to_go),
        food_line("🥩 meat", state.food_meat),
        food_line("🐟 fish", state.food_fish),
        food_line("🍵 matcha", state.food_matcha),
        Line::from(""),
        // Tools
        Line::from(Span::styled("── TOOLS ────────────", Style::default().fg(Color::DarkGray))),
        tool_line("⛏", "obsidian_pick", state.tool_pickaxe),
        tool_line("🪓", "basalt_axe", state.tool_axe),
        tool_line("🧤", "geo_gloves", state.tool_gloves),
        Line::from(""),
        // Activity
        Line::from(vec![
            Span::styled("📍 ", Style::default().fg(Color::Blue)),
            Span::styled(state.agent_status.clone(), Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled("🎯 ", Style::default().fg(Color::Blue)),
            Span::styled(state.current_activity.clone(), Style::default().fg(Color::Gray)),
        ]),
    ];

    // Trim trailing empty lines if panel is short.
    while lines.last().map(|l: &Line| l.spans.is_empty() || l.spans.iter().all(|s| s.content.trim().is_empty())).unwrap_or(false) {
        lines.pop();
    }

    let paragraph = Paragraph::new(lines)
        .block(Block::default().title(" STATUS ").borders(Borders::ALL))
        .wrap(ratatui::widgets::Wrap { trim: true });

    f.render_widget(paragraph, area);
}

fn hunger_color(state: &str) -> Color {
    match state {
        "starving" => Color::Red,
        "hungry" => Color::Yellow,
        _ => Color::Green,
    }
}

fn render_log(f: &mut Frame, area: Rect, state: &AppState) {
    // area.height - 2 for borders
    let visible_lines = area.height.saturating_sub(2) as usize;
    let total = state.log_entries.len();

    // log_entries is newest-first; scroll=0 means show newest entries at bottom
    // scroll=N means go N lines into the past
    let start = state.log_scroll.min(total.saturating_sub(visible_lines));
    let end = (start + visible_lines).min(total);

    // We want entries displayed oldest-at-top within the visible window.
    // Since entries are newest-first, slice [start..end] and reverse.
    let items: Vec<ListItem> = state
        .log_entries
        .iter()
        .skip(start)
        .take(visible_lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|entry| {
            let (level_str, level_color) = match entry.level {
                LogLevel::Error => ("ERR ", Color::Red),
                LogLevel::Warn => ("WARN", Color::Yellow),
                LogLevel::Info => ("INFO", Color::White),
                LogLevel::Debug => ("DBG ", Color::DarkGray),
            };
            let line = Line::from(vec![
                Span::styled(
                    format!("[{}] ", entry.timestamp),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!("{level_str}  "),
                    Style::default().fg(level_color),
                ),
                Span::styled(entry.message.clone(), Style::default().fg(level_color)),
            ]);
            ListItem::new(line)
        })
        .collect();

    let _ = end; // suppress unused warning

    let scroll_indicator = if state.log_scroll > 0 {
        format!(" LOG (scroll: -{}) ", state.log_scroll)
    } else {
        " LOG ".to_string()
    };

    let list = List::new(items)
        .block(Block::default().title(scroll_indicator).borders(Borders::ALL));

    f.render_widget(list, area);
}

fn render_input(f: &mut Frame, area: Rect, state: &AppState) {
    let mode = state.mode_label();
    let text = format!("[{mode}] > {}_", state.input_buffer);

    let paragraph = Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL))
        .style(Style::default().fg(Color::White));

    f.render_widget(paragraph, area);
}
