# midnight-city-agent

An autonomous survival agent for [Midnight City](https://midnight.city) — a browser-based, multi-agent game world. The agent mines ore, sells it for crystal, stocks food to stay alive, acquires tools from the Volcano district, and then roams freely using a local [Ollama](https://ollama.com) LLM. A full [ratatui](https://github.com/ratatui/ratatui) TUI provides a live map, inventory panel, scrollable log, and a MUD-style command prompt for manual override.

```
╔══════════════════════════════════╦══════════════════════╗
║  MAP [14,35]                     ║  STATUS              ║
║                                  ║  MODE: AUTO:FOOD     ║
║  ⊕ Central Plaza          ·      ║  Space: central      ║
║                                  ║                      ║
║  ⛏  mines-worksite               ║  💎 Crystal   402    ║
║  @  ← you                        ║  ⛏  Ore         0    ║
║                                  ║  🪙 Meme         0    ║
║                                  ║  ❤  Hunger   fine    ║
║                                  ║                      ║
║                                  ║  ── FOOD ──────────  ║
║                                  ║    to_go     0/ 25   ║
║                                  ║    meat      0/ 25   ║
║                                  ║    fish      0/ 25   ║
║                                  ║    matcha    0/ 25   ║
║                                  ║                      ║
║                                  ║  ── TOOLS ─────────  ║
║                                  ║    ⛏ obsidian_pick ✓ ║
║                                  ║    🪓 basalt_axe    ✓ ║
║                                  ║    🧤 geo_gloves    ✓ ║
╠══════════════════════════════════╩══════════════════════╣
║  [14:31:40] INFO  all tools acquired — entering food…   ║
║  [14:31:38] INFO  buying tool inv_key=obsidian_pickaxe  ║
╠═════════════════════════════════════════════════════════╣
║  [AUTO:FOOD] > _                                        ║
╚═════════════════════════════════════════════════════════╝
```

---

## Contents

- [How it works](#how-it-works)
- [Prerequisites](#prerequisites)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Phase system](#phase-system)
- [TUI keyboard controls](#tui-keyboard-controls)
- [Manual commands](#manual-commands)
- [Architecture](#architecture)
- [Known limitations](#known-limitations)
- [Contributing](#contributing)
- [License](#license)

---

## How it works

The agent runs a deterministic three-phase startup loop before handing control to an LLM:

1. **Tools phase** — travels to the Volcano district and purchases an obsidian pickaxe, basalt axe, and geothermal gloves (18 crystal each). Without these, mining and crafting are less efficient.
2. **Food phase** — returns to Central and stocks each food type (to-go food, meat, fish, matcha smoothie) to a soft limit of 25 units, so it can survive extended away trips.
3. **Normal phase** — maintains a crystal surplus (target 1 000, floor 500) by mining ore and selling it. Once the surplus is met, [Ollama](https://ollama.com) chooses what to do next (explore, trade, socialise, etc.). Hunger is always overridden with a hard-coded deterministic sequence regardless of phase.

The TUI displays a live map of the current district, a full inventory/tool panel, a scrollable log, and an input line. Pressing `Esc` or typing `manual` drops into manual mode where you can issue MUD-style commands or paste raw JSON actions. Pressing `Esc` again returns to auto.

---

## Prerequisites

| Requirement | Notes |
|---|---|
| [Nix](https://nixos.org) | Recommended. `nix develop` provides a fully pinned dev shell with Rust and all dependencies. |
| Rust ≥ 1.75 | If not using Nix, install via your system package manager. |
| [Ollama](https://ollama.com) | Must be running locally (or pointed at via `OLLAMA_URL`). Default model: `gemma4:26b` |
| Midnight City credentials | `MCITY_OBSERVER_URL`, `MCITY_API_TOKEN`, `MCITY_AGENT_ID` |

---

## Quick start

```bash
# 1. Clone
git clone https://github.com/nixedge/midnight-city-agent
cd midnight-city-agent

# 2. Copy and populate the env file
cp .env.example .env
$EDITOR .env

# 3. Enter the dev shell
nix develop

# 4. Build
cargo build --release

# 5. Run
./target/release/midnight-city-agent
```

Logs are written simultaneously to the TUI log panel and to `agent.log` in the working directory. To increase log verbosity:

```bash
RUST_LOG=midnight_city_agent=debug ./target/release/midnight-city-agent
```

---

## Configuration

All configuration is via environment variables (or a `.env` file loaded by [dotenvy](https://github.com/allan2/dotenvy)).

| Variable | Required | Default | Description |
|---|---|---|---|
| `MCITY_OBSERVER_URL` | ✓ | — | Base URL of the Midnight City observer API, e.g. `https://observer.midnight.city` |
| `MCITY_API_TOKEN` | ✓ | — | Bearer token for authenticated API calls |
| `MCITY_AGENT_ID` | ✓ | — | UUID of the agent to control |
| `OLLAMA_URL` | | `http://localhost:11434` | URL of the Ollama instance |
| `OLLAMA_MODEL` | | `mistral` | Model to use for Normal-phase roaming |
| `RUST_LOG` | | `midnight_city_agent=info` | Log filter (see [tracing docs](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html)) |

### `.env.example`

```dotenv
MCITY_OBSERVER_URL=https://observer.midnight.city
MCITY_API_TOKEN=your_token_here
MCITY_AGENT_ID=user-agent-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx
OLLAMA_URL=http://localhost:11434
OLLAMA_MODEL=gemma4:26b
```

---

## Phase system

```
Startup
   │
   ▼
┌──────────────────────────────────────────────────┐
│  TOOLS phase                                     │
│  • Earn crystal until ≥ 60 (tools cost 18 each)  │
│  • Travel to Volcano district                    │
│  • Buy obsidian pickaxe, basalt axe, geo gloves  │
└──────────────────────┬───────────────────────────┘
                       │ all 3 tools owned
                       ▼
┌──────────────────────────────────────────────────┐
│  FOOD phase                                      │
│  • Earn crystal until ≥ 150                      │
│  • Travel to Central district                    │
│  • Buy each food type up to soft limit (25)      │
│    to_go_food · meat · fish · matcha_smoothie    │
└──────────────────────┬───────────────────────────┘
                       │ all 4 types ≥ 25
                       ▼
┌──────────────────────────────────────────────────┐
│  NORMAL phase                                    │
│  • Mine 100 ore → sell for 300 crystal           │
│  • Maintain crystal target (1 000) / floor (500) │
│  • On surplus: ask Ollama for next action        │
│  • Top up food when any type drops below 25      │
└──────────────────────────────────────────────────┘

At any phase — HUNGER OVERRIDE (highest priority):
  starving  → eat from inventory → or sell ore → or sell meme_coin
            → or buy food with all available crystal → or mine more
  hungry    → eat if food available; otherwise continue phase
```

### Key constants

| Constant | Value | Meaning |
|---|---|---|
| `TOOLS_BUY_THRESHOLD` | 60 | Minimum crystal before travelling to Volcano for tools |
| `FOOD_PHASE_THRESHOLD` | 150 | Minimum crystal before starting a food buying run |
| `FOOD_SOFT_LIMIT` | 25 | Buy food up to this level per type |
| `FOOD_HARD_LIMIT` | 50 | Never buy above this level (hunger override cap) |
| `ORE_SELL_BATCH` | 100 | Accumulate this much ore before walking to the merchant |
| `CRYSTAL_TARGET` | 1 000 | Crystal surplus target in Normal phase |
| `CRYSTAL_FLOOR` | 500 | Crystal surplus floor; mine more if below this |

---

## TUI keyboard controls

| Key | Action |
|---|---|
| `q` | Quit (only when input line is empty) |
| `Ctrl+C` | Quit unconditionally |
| `l` / `L` | Toggle log panel |
| `PgUp` | Scroll log backwards (older entries) |
| `PgDn` | Scroll log forwards (newer entries) |
| `Enter` | Submit command from input line |
| `Esc` | Clear input line; if in Manual mode, return to Auto |
| Any printable character | Append to input line |
| `Backspace` | Delete last character from input line |

---

## Manual commands

Type a command at the `>` prompt and press `Enter`. The agent switches to Manual mode automatically when you submit a game action. Type `auto` or press `Esc` to return to Auto mode.

### Mode switching

| Command | Effect |
|---|---|
| `auto` | Return to fully autonomous mode |
| `manual` | Hold in Manual; agent waits for your commands |
| `task stock` | Run crystal-stocking loop then return to Auto |
| `task food` | Run food-buying loop then return to Auto |

### Navigation

| Command | Action sent |
|---|---|
| `go central` | `travel_to_district: central` |
| `go mines` | `move_to: mines-worksite` |

### Actions

| Command | Action sent |
|---|---|
| `eat` | `eat` |
| `mine` / `work` | `engage mines-worksite mine_ore` |
| `sell ore` | `trade Central Merchant East itemId=ore qty=1` |
| `sell meme` | `trade Central Crypto Merchant itemId=meme_coin qty=1` |
| `enter <id>` | `enter_building buildingId=<id>` |
| `exit` | `exit_building` |
| `say <text>` | `shout_message text=<text>` |
| `shout <text>` | `shout_message text=<text>` |
| `{…}` | Raw JSON action (passed through directly) |

---

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│  main.rs                                                    │
│  • reads config from env / .env                            │
│  • initialises tracing (TuiLayer + file appender)          │
│  • connects session, builds GameMap                         │
│  • spawns: heartbeat task, TUI blocking thread             │
│  • runs agent loop; tokio::select! on agent / TUI / Ctrl+C │
└────────────┬──────────────────────────────┬────────────────┘
             │                              │
    async    ▼                    blocking  ▼
┌────────────────────────┐   ┌──────────────────────────────┐
│  agent.rs              │   │  tui.rs                      │
│  AgentLoop::step()     │   │  Tui::run() @ 10 fps         │
│  every ~1 s:           │   │  • render map canvas         │
│  1. recent_events()    │   │  • render status panel       │
│  2. gather_world_state │   │  • render log panel          │
│     (7 parallel API    │   │  • render input line         │
│      calls via mcity)  │   │  • handle key events         │
│  3. sync → AppState    │   │  • execute commands          │
│  4. phase dispatch     │   └──────────────────────────────┘
│     or Ollama chat     │
│  5. submit_action()    │
└───────────┬────────────┘
            │ Arc<RwLock<AppState>>
            └──────────────────────────── shared with TUI
                                          and TuiLayer
```

### Module summary

| Module | Responsibility |
|---|---|
| `main.rs` | Entry point, wiring, graceful shutdown |
| `app.rs` | Shared state: `AppState`, `Phase`, `AgentMode`, `LogEntry` |
| `agent.rs` | Core loop, phase logic, hunger override, world-state condensing, action patching |
| `map.rs` | `GameMap`: distance, nearest-neighbour routing, navigation context for prompts |
| `mcity.rs` | HTTP client for the Midnight City observer API; session & heartbeat management |
| `ollama.rs` | Ollama chat API wrapper; JSON schema enforcement; model pull |
| `tui.rs` | ratatui rendering; `TuiLayer` tracing subscriber; keyboard handling |
| `input.rs` | MUD-style command parser |

### Data flow (one agent tick)

```
MidnightCityClient
  context() ──┐
  needs()  ──┤
  areas()  ──┤  tokio::try_join!  ──▶  condense_world_state()
  agents() ──┤                              │
  nav()    ──┤                              ▼
  merch()  ──┤                    Phase dispatch
  inv()    ──┘                    (tools / food / normal / hunger)
                                            │
                                  ┌─────────┴──────────┐
                              deterministic         OllamaClient
                              action               .chat(prompt)
                                  └─────────┬──────────┘
                                            │
                                  patch_action() (fill missing fields)
                                            │
                                  submit_action() ──▶ POST /api/actions
```

---

## Known limitations

The following are known gaps and intentional shortcuts. Contributions to address any of these are welcome.

### API & networking

- **No request timeouts on game API calls.** The `reqwest` client used for Midnight City API calls has no timeout configured. A slow or unresponsive server will hang the agent indefinitely. Only the Ollama inference client has a timeout (45 s). Fix: add `.timeout(Duration::from_secs(10))` to the game HTTP client in `mcity.rs`.

- **Stale event re-logging.** `recent_events()` returns the same server-side event window on every 1-second tick. Events from the current game tick are logged on every poll tick until the game advances. This is cosmetic noise in the log only and does not cause duplicate actions.

### Merchant & trade logic

- **Hardcoded merchant names.** Tool and food merchants are matched by exact `merchantName` strings (e.g. `"Volcano Obsidian Pickaxe Toolsmith"`). If the game renames a merchant the agent will silently fail to buy from it and fall back to earning crystal in a loop. The merchant names should ideally be discovered dynamically from the merchant list.

- **Single ore buyer.** Ore is always sold to `"Central Merchant East"`. Other ore-buying merchants are not consulted. If that merchant is unavailable the sell action fails and the agent retries every tick.

- **`batchMultiple` ignored.** Food trades have a `batchMultiple` field (observed value: 50). The agent always buys one batch (`minQuantity` crystal). If the server requires a multiple-of-`batchMultiple` quantity and `minQuantity` is not already a valid multiple, the trade will fail.

- **No multi-district food sourcing.** Food merchants are assumed to be in the Central district only. If those merchants run out of stock (if game mechanics support that), the agent has no fallback.

- **`FOOD_HARD_LIMIT` not enforced in buying functions.** The constant exists and is used to cap hunger-override purchases, but the regular `buy_specific_food` path only checks `FOOD_SOFT_LIMIT`. An agent that is bought food externally (or picks it up) could drift above the hard limit without this being caught.

### Phase & state management

- **Phase resets on restart.** `Phase` and `buying_sentinel` live in `AppState` which is re-initialised to `Phase::Tools` on every startup. On the first tick after startup the agent detects owned tools/food and skips phases quickly, but there is always at least one tick of unnecessary phase-check work.

- **No hunger-triggered sleep fallback.** If the agent is starving and has no food, no crystal, and no ore — and the mine is busy — it will loop indefinitely trying to engage the worksite. There is no fallback to `sleep` or wait in place.

### LLM / Normal phase

- **Ollama roaming quality is model-dependent.** In Normal phase with a crystal surplus the agent asks Ollama for the next action. Response quality, hallucination rate, and action validity vary significantly by model. The agent patches incomplete actions (fills in missing fields like `areaId` or `targetAgentId`) but cannot recover from fundamentally invalid JSON that passes schema validation.

- **No Ollama rate limiting.** In Normal phase the agent calls Ollama on every tick where there is a surplus. With a 1-second tick rate this can be up to 60 Ollama requests per minute.

- **Speak actions may appear to loop in the log.** If Ollama generates a `speak` action, the speak fires once, then the `agent_spoke` event appears in `recent_events` on every subsequent tick until the game tick advances, causing repeated log lines. The action is not resubmitted; this is log noise only.

### TUI & interface

- **Map canvas shows current space only.** Only locations in the agent's current `spaceId` are rendered on the canvas. With 418 total locations across all districts, cross-district overview is not available.

- **No persona creation or management.** The agent fetches a persona string from `/api/agents/{id}` (checking `persona`, `bio`, `description`, `backstory` fields) and injects it into the Ollama system prompt. There is no mechanism to create, edit, or update the persona through the agent.

- **`threads` / `thread_messages` APIs implemented but unused.** The conversation-history endpoints are available in `mcity.rs` but the agent never reads or acts on NPC conversation threads.

- **No building interaction in Auto mode.** `enter_building` and `exit_building` are available as manual commands but are not part of any autonomous phase logic.

---

## Contributing

1. Fork the repository and create a feature branch.
2. Run `cargo test` before submitting a PR.
3. Keep the deterministic survival logic separate from the Ollama path — the agent must be able to survive indefinitely without an LLM.
4. Follow the existing pattern of releasing `state.write()` guards before any `tracing::` call to avoid deadlocks with `TuiLayer`.

---

## License

Copyright 2026 NixEdge, LLC.
Licensed under the [Apache License, Version 2.0](LICENSE).
See [NOTICE](NOTICE) for attribution details.
