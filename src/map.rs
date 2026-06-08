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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_map() -> GameMap {
        let areas = serde_json::json!({
            "areas": [
                {
                    "id": "central-plaza",
                    "name": "Central Plaza",
                    "anchor": {"spaceId": "central", "x": 0.0, "y": 0.0},
                    "kind": "plaza"
                },
                {
                    "id": "mines-worksite",
                    "name": "Mines",
                    "anchor": {"spaceId": "central", "x": 30.0, "y": 40.0},
                    "kind": "worksite"
                },
                {
                    "id": "volcano-peak",
                    "name": "Volcano Peak",
                    "anchor": {"spaceId": "volcano", "x": 50.0, "y": 50.0},
                    "kind": "worksite"
                }
            ]
        });
        let merchants = serde_json::json!({
            "merchants": [
                {
                    "trade": {
                        "merchantName": "Central Merchant East",
                        "itemId": "crystal"
                    },
                    "position": {"spaceId": "central", "x": 80.0, "y": 60.0}
                }
            ]
        });
        GameMap::build(&areas, &merchants)
    }

    #[test]
    fn dist_same_space() {
        let map = test_map();
        // 3-4-5 triangle: sqrt(30² + 40²) = 50
        let d = map.dist("central-plaza", "mines-worksite").expect("same space");
        assert!((d - 50.0).abs() < 1e-6, "expected 50.0, got {d}");
    }

    #[test]
    fn dist_different_spaces_returns_none() {
        let map = test_map();
        assert!(map.dist("central-plaza", "volcano-peak").is_none());
    }

    #[test]
    fn dist_unknown_location_returns_none() {
        let map = test_map();
        assert!(map.dist("central-plaza", "nowhere").is_none());
    }

    #[test]
    fn plan_stops_nearest_neighbour() {
        let map = test_map();
        // From central-plaza (0,0):
        //   mines-worksite (30,40) is 50 units away
        //   Central Merchant East (80,60) is 100 units away
        // Greedy should pick mines first, then merchant.
        let order = map.plan_stops("central-plaza", &["Central Merchant East", "mines-worksite"]);
        assert_eq!(order, vec!["mines-worksite", "Central Merchant East"]);
    }

    #[test]
    fn plan_stops_empty_returns_empty() {
        let map = test_map();
        assert!(map.plan_stops("central-plaza", &[]).is_empty());
    }

    #[test]
    fn plan_stops_cross_space_placed_last() {
        let map = test_map();
        // volcano-peak is in a different space — treated as infinitely far.
        let order = map.plan_stops("central-plaza", &["volcano-peak", "mines-worksite"]);
        assert_eq!(order[0], "mines-worksite");
        assert_eq!(order[1], "volcano-peak");
    }

    #[test]
    fn route_cost_known_path() {
        let map = test_map();
        // plaza→mines = 50, mines→merchant = sqrt((80-30)²+(60-40)²) = sqrt(2500+400) ≈ 53.85
        let cost = map.route_cost(&["central-plaza", "mines-worksite", "Central Merchant East"]);
        assert!(cost > 103.0 && cost < 104.0, "unexpected cost {cost}");
    }

    #[test]
    fn route_cost_cross_space_leg_skipped() {
        let map = test_map();
        // plaza→volcano is cross-space, so that leg is skipped (dist returns None).
        let cost = map.route_cost(&["central-plaza", "volcano-peak"]);
        assert_eq!(cost, 0.0);
    }

    #[test]
    fn action_to_same_space_gives_move_to() {
        let map = test_map();
        let action = map.action_to("mines-worksite", "central");
        assert_eq!(action["kind"], "move_to");
        assert_eq!(action["destination"]["areaId"], "mines-worksite");
    }

    #[test]
    fn action_to_different_space_gives_travel() {
        let map = test_map();
        let action = map.action_to("volcano-peak", "central");
        assert_eq!(action["kind"], "travel_to_district");
        assert_eq!(action["districtId"], "volcano");
    }

    #[test]
    fn action_to_unknown_target_gives_move_to_fallback() {
        let map = test_map();
        let action = map.action_to("nowhere", "central");
        assert_eq!(action["kind"], "move_to");
        assert_eq!(action["destination"]["areaId"], "nowhere");
    }

    #[test]
    fn navigation_context_lists_nearby_locations() {
        let map = test_map();
        let ctx = map.navigation_context("central-plaza", "central", 10);
        assert!(ctx.contains("mines-worksite") || ctx.contains("Mines"), "got: {ctx}");
        assert!(ctx.contains("Central Merchant East"), "got: {ctx}");
        // volcano-peak is in a different space — should not appear
        assert!(!ctx.contains("volcano"), "got: {ctx}");
    }

    #[test]
    fn navigation_context_unknown_origin_returns_error_string() {
        let map = test_map();
        let ctx = map.navigation_context("nowhere", "central", 10);
        assert!(ctx.contains("nowhere"), "got: {ctx}");
    }

    #[test]
    fn len_counts_all_locations() {
        let map = test_map();
        // 3 areas + 1 merchant = 4
        assert_eq!(map.len(), 4);
    }
}
