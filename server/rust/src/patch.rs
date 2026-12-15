//! Patch hash cache (patch-hash-cache.cjs) and snapshot cloning
//! (patch-selective-clone.cjs).

use crate::hash::{calculate_hash, collect_touched_top_level_keys};
use serde_json::Value;
use std::collections::HashMap;

const PRIME_MULTIPLIER: u32 = 31;
const SEED_OBJECT: u32 = 17;

/// patch-hash-cache.cjs memoizes per ROOT OBJECT (a WeakMap), so a replaced
/// database never inherits the previous one's per-key hashes. `gen` is that
/// identity: the db cache bumps it whenever it swaps the document.
pub struct PatchCache {
    hashes: HashMap<String, u32>,
    gen: u64,
}

impl PatchCache {
    pub fn new() -> Self {
        Self { hashes: HashMap::new(), gen: u64::MAX }
    }

    pub fn build(&mut self, database: &Value) -> u32 {
        self.hashes.clear();
        if let Value::Object(map) = database {
            for (k, v) in map {
                self.hashes.insert(k.clone(), calculate_hash(v));
            }
        }
        self.compose(database)
    }

    fn compose(&self, database: &Value) -> u32 {
        let Value::Object(map) = database else {
            return calculate_hash(database);
        };
        let mut root_hash = SEED_OBJECT;
        for (k, v) in map {
            let value_hash = self.hashes.get(k).copied().unwrap_or_else(|| calculate_hash(v));
            root_hash = root_hash.wrapping_add(
                calculate_hash(&Value::String(k.clone()))
                    .wrapping_mul(PRIME_MULTIPLIER)
                    .wrapping_add(value_hash),
            );
        }
        root_hash
    }

    /// hash(database): reuses per-key hashes as long as `gen` matches; a new
    /// generation (a replaced document) rebuilds once from scratch.
    pub fn hash(&mut self, database: &Value, gen: u64) -> u32 {
        if self.gen != gen {
            let h = self.build(database);
            self.gen = gen;
            return h;
        }
        self.compose(database)
    }

    /// Adopt the generation the document now lives under (the patch route
    /// updates the state, then swaps the document in).
    pub fn adopt_gen(&mut self, gen: u64) {
        self.gen = gen;
    }

    pub fn key_hashes(&self, database: &Value) -> Vec<(String, u32)> {
        let Value::Object(map) = database else { return Vec::new() };
        map.iter()
            .map(|(k, v)| (k.clone(), self.hashes.get(k).copied().unwrap_or_else(|| calculate_hash(v))))
            .collect()
    }

    pub fn update(&mut self, previous: &Value, next: &Value, patch: &Value, gen: u64) -> u32 {
        let Value::Object(next_map) = next else {
            return calculate_hash(next);
        };
        if self.gen != gen {
            self.build(previous);
        }
        let (keys, touches_root) = collect_touched_top_level_keys(patch);
        let previous_is_object = previous.as_object().is_some();
        if touches_root || !previous_is_object {
            self.hashes.clear();
            for (k, v) in next_map {
                self.hashes.insert(k.clone(), calculate_hash(v));
            }
        } else {
            for key in &keys {
                if let Some(value) = next_map.get(key) {
                    self.hashes.insert(key.clone(), calculate_hash(value));
                } else {
                    self.hashes.remove(key);
                }
            }
        }
        let hash = self.compose(next);
        self.gen = gen;
        hash
    }
}

impl Default for PatchCache {
    fn default() -> Self {
        Self::new()
    }
}

/// clonePatchSnapshot: root stays independent; untouched branches are shared
/// (deep clone here — Rust shares nothing, so the result is always safe).
pub fn clone_patch_snapshot(database: &Value, patch: &Value) -> Value {
    let Value::Object(map) = database else {
        return database.clone();
    };
    let (keys, touches_root) = collect_touched_top_level_keys(patch);
    if touches_root {
        return database.clone();
    }
    let mut snapshot = map.clone();
    for key in &keys {
        if let Some(value) = snapshot.get_mut(key) {
            *value = value.clone();
        }
    }
    Value::Object(snapshot)
}

pub fn use_hashmap() {
    let _ = HashMap::<String, u32>::new();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_rehashes_touched_keys() {
        let prev = serde_json::json!({ "a": 1, "b": 2, "c": [3] });
        let mut cache = PatchCache::new();
        let hash = cache.build(&prev);
        assert_eq!(hash, cache.hash(&prev, 7));
        let next = serde_json::json!({ "a": 9, "b": 2, "c": [3] });
        let patch = serde_json::json!([{ "op": "replace", "path": "/a", "value": 9 }]);
        let updated = cache.update(&prev, &next, &patch, 7);
        assert_eq!(updated, cache.hash(&next, 7));
        // Cache hit: modifying value with stale gen=7 keeps cached per-key hashes until gen bumps.
        assert_eq!(cache.gen, 7);
        assert_eq!(cache.hashes.get("a").copied(), Some(calculate_hash(&next["a"])));
        let stale_probe = serde_json::json!({ "a": 12345, "b": 2, "c": [3] });
        assert_eq!(cache.hash(&stale_probe, 7), updated, "same gen should hit cache");
        assert_eq!(cache.hash(&stale_probe, 8), calculate_hash(&stale_probe), "bumped gen rebuilds");
    }

    #[test]
    fn root_ops_rebuild() {
        let prev = serde_json::json!({ "a": 1 });
        let mut cache = PatchCache::new();
        cache.build(&prev);
        let next = serde_json::json!({ "b": 2 });
        let patch = serde_json::json!([{ "op": "add", "path": "", "value": { "b": 2 } }]);
        let updated = cache.update(&prev, &next, &patch, 7);
        assert_eq!(updated, calculate_hash(&next));
        assert_eq!(updated, cache.hash(&next, 7));
        assert!(cache.hashes.get("a").is_none());
        assert_eq!(cache.hashes.get("b").copied(), Some(calculate_hash(&next["b"])));
    }
}