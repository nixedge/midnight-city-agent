use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum LocationKind {
    Area { area_kind: String },
    Merchant { item_id: String },
}

#[derive(Debug, Clone)]
pub struct Location {
    pub id:       String,
    pub name:     String,
    pub space_id: String,
    pub x:        f64,
    pub y:        f64,
    pub kind:     LocationKind,
}

impl Location {
    pub fn dist_to(&self, other: &Location) -> f64 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }

    pub fn is_merchant(&self) -> bool {
        matches!(self.kind, LocationKind::Merchant { .. })
    }
}

pub struct GameMap {
    locations: HashMap<String, Location>,
}

impl GameMap {
    /// Build from raw API responses.  Call once at startup; wrap result in Arc.
    /// Areas are keyed by area `id`; merchants by their `merchantName`.
    pub fn build(areas_json: &Value, merchants_json: &Value) -> Self {
        let mut locations = HashMap::new();

        if let Some(arr) = areas_json["areas"].as_array() {
            for a in arr {
                let id       = match a["id"].as_str()       { Some(s) => s, None => continue };
                let name     = a["name"].as_str().unwrap_or(id);
                let space_id = a["anchor"]["spaceId"].as_str().unwrap_or("").to_string();
                let x        = a["anchor"]["x"].as_f64().unwrap_or(0.0);
                let y        = a["anchor"]["y"].as_f64().unwrap_or(0.0);
                let area_kind = a["kind"].as_str().unwrap_or("").to_string();
                locations.insert(id.to_string(), Location {
                    id: id.to_string(), name: name.to_string(), space_id, x, y,
                    kind: LocationKind::Area { area_kind },
                });
            }
        }

        if let Some(arr) = merchants_json["merchants"].as_array() {
            for m in arr {
                let name     = match m["trade"]["merchantName"].as_str() { Some(s) => s, None => continue };
                let space_id = m["position"]["spaceId"].as_str().unwrap_or("").to_string();
                let x        = m["position"]["x"].as_f64().unwrap_or(0.0);
                let y        = m["position"]["y"].as_f64().unwrap_or(0.0);
                let item_id  = m["trade"]["itemId"].as_str().unwrap_or("").to_string();
                locations.insert(name.to_string(), Location {
                    id: name.to_string(), name: name.to_string(), space_id, x, y,
                    kind: LocationKind::Merchant { item_id },
                });
            }
        }

        Self { locations }
    }

    pub fn get(&self, id: &str) -> Option<&Location> {
        self.locations.get(id)
    }

    pub fn locations(&self) -> impl Iterator<Item = &Location> {
        self.locations.values()
    }

    pub fn len(&self) -> usize {
        self.locations.len()
    }

    /// Euclidean distance between two locations.
    /// Returns None when they are in different spaces (no direct walk possible).
    pub fn dist(&self, a: &str, b: &str) -> Option<f64> {
        let la = self.locations.get(a)?;
        let lb = self.locations.get(b)?;
        (la.space_id == lb.space_id).then(|| la.dist_to(lb))
    }

    /// Greedy nearest-neighbour ordering of `stops` starting from `from`.
    /// Always picks the closest unvisited stop next, minimising total walk distance.
    /// Stops in a different space than `from` are placed last (treated as infinitely far).
    pub fn plan_stops(&self, from: &str, stops: &[&str]) -> Vec<String> {
        let mut remaining: Vec<String> = stops.iter().map(|s| s.to_string()).collect();
        let mut result = Vec::with_capacity(remaining.len());
        let mut current = from.to_string();

        while !remaining.is_empty() {
            let best_idx = remaining
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    let da = self.dist(&current, a).unwrap_or(f64::INFINITY);
                    let db = self.dist(&current, b).unwrap_or(f64::INFINITY);
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(i, _)| i);

            if let Some(idx) = best_idx {
                let chosen = remaining.remove(idx);
                current = chosen.clone();
                result.push(chosen);
            } else {
                break;
            }
        }
        result
    }

    /// Total Euclidean distance of visiting waypoints in order.
    /// Skips legs where either endpoint is in a different space.
    pub fn route_cost(&self, waypoints: &[&str]) -> f64 {
        waypoints
            .windows(2)
            .filter_map(|pair| self.dist(pair[0], pair[1]))
            .sum()
    }

    /// Compact distance summary relative to `current_area_id`, filtered to `space_id`.
    /// Returns up to `max_entries` closest locations, formatted for the Ollama prompt.
    pub fn navigation_context(&self, current_area_id: &str, space_id: &str, max_entries: usize) -> String {
        let from = match self.locations.get(current_area_id) {
            Some(loc) => loc,
            None => return format!("('{current_area_id}' not in map)"),
        };

        let mut entries: Vec<(&Location, u32)> = self.locations
            .values()
            .filter(|loc| loc.space_id == space_id && loc.id != current_area_id)
            .map(|loc| (loc, from.dist_to(loc) as u32))
            .collect();

        entries.sort_by_key(|(_, d)| *d);
        entries.truncate(max_entries);

        if entries.is_empty() {
            return String::new();
        }

        entries
            .iter()
            .map(|(loc, d)| format!("{} ({}u)", loc.name, d))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Returns the game action to navigate toward `target`.
    /// For areas in the same space: move_to.
    /// For areas in a different space: travel_to_district.
    /// Note: merchant targets require a `trade` action (caller's responsibility).
    pub fn action_to(&self, target: &str, current_space_id: &str) -> Value {
        match self.locations.get(target) {
            Some(loc) if loc.space_id == current_space_id => {
                serde_json::json!({"kind": "move_to", "destination": {"areaId": target}})
            }
            Some(loc) => {
                serde_json::json!({"kind": "travel_to_district", "districtId": loc.space_id})
            }
            None => {
                serde_json::json!({"kind": "move_to", "destination": {"areaId": target}})
            }
        }
    }
}
