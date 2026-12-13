//! Upstream plugin storage fold-in (upstream-plugin-storage.cjs): _coldplugin
//! and _coldpluginIndex layouts read from cold storage map back to plain
//! plugin keys.

use serde_json::{json, Map, Value};

pub const LEGACY_MAP_KEY: &str = "_coldplugin";
pub const INDEX_KEY: &str = "_coldpluginIndex";
pub const INDEX_TYPE: &str = "risu-plugin-storage-index";
pub const INDEX_VERSION: i64 = 1;
const SHADOWED_SAMPLE_LIMIT: usize = 200;

pub fn is_reserved_key(key: &str) -> bool {
    key == INDEX_KEY || key == LEGACY_MAP_KEY
}

pub fn reserved_keys() -> Vec<&'static str> {
    vec![LEGACY_MAP_KEY, INDEX_KEY]
}

pub fn has_reserved_keys(storage: &Value) -> bool {
    let Some(map) = storage.as_object() else { return false };
    map.contains_key(INDEX_KEY) || map.contains_key(LEGACY_MAP_KEY)
}

pub struct ReadCold<'a> {
    pub read: &'a mut dyn FnMut(String) -> Option<Value>,
}

pub struct ResolveResult {
    pub assign: Vec<(String, Value)>,
    pub record: Option<Value>,
    pub restored: usize,
    pub failed: usize,
}

pub fn resolve_upstream_plugin_storage(
    storage: &Value,
    read_cold: &mut dyn FnMut(String) -> Option<Value>,
    is_present: &dyn Fn(&str) -> bool,
    source: &str,
) -> ResolveResult {
    let mut assign: Vec<(String, Value)> = Vec::new();
    let mut assigned: Vec<String> = Vec::new();
    let mut record = json!({ "source": source, "at": crate::state::now_ms() });
    let mut failed = 0usize;
    let mut keep_record = false;

    let storage_map = storage.as_object();
    let index_entries: Vec<(String, EntryKind)> = {
        let mut entries: Vec<(String, EntryKind)> = Vec::new();
        if let (Some(_map), Some(pointer)) = (storage_map, storage_map.and_then(|m| m.get(INDEX_KEY))) {
            record.as_object_mut().unwrap().insert("pointer".into(), pointer.clone());
            keep_record = true;
            let valid_pointer = pointer.as_str().map(|s| !s.is_empty()).unwrap_or(false);
            if !valid_pointer {
                record.as_object_mut().unwrap().insert("pointerError".into(), json!("invalid pointer"));
                failed += 1;
            } else {
                let index = read_cold(pointer.as_str().unwrap().to_string());
                match index {
                    None => {
                        record.as_object_mut().unwrap().insert("pointerError".into(), json!("index item not found"));
                        failed += 1;
                    }
                    Some(index) => {
                        if index.get("type").and_then(|t| t.as_str()) != Some(INDEX_TYPE) {
                            record.as_object_mut().unwrap().insert("pointerError".into(), json!("not a plugin storage index"));
                            failed += 1;
                        } else if index.get("version").and_then(|v| v.as_i64()) != Some(INDEX_VERSION) {
                            record.as_object_mut().unwrap().insert(
                                "pointerError".into(),
                                json!(format!("unsupported index version {}", index.get("version").unwrap_or(&Value::Null))),
                            );
                            failed += 1;
                        } else {
                            let list = index.get("entries").and_then(|e| e.as_array());
                            let trash = index.get("trash").and_then(|e| e.as_array());
                            match (list, trash) {
                                (Some(list), Some(trash)) => {
                                    for entry in list {
                                        let Some(k) = entry.get("k").and_then(|v| v.as_str()) else { continue };
                                        let kind = if let Some(l) = entry.get("l").and_then(|v| v.as_str()) {
                                            EntryKind::Large(l.to_string())
                                        } else if let Some(s) = entry.get("s").and_then(|v| v.as_str()) {
                                            EntryKind::Json(s.to_string())
                                        } else {
                                            continue;
                                        };
                                        if let Some(existing) = entries.iter_mut().find(|e| e.0.as_str() == k) {
                                            *existing = (k.to_string(), kind);
                                        } else {
                                            entries.push((k.to_string(), kind));
                                        }
                                    }
                                    record.as_object_mut().unwrap().insert("trashCount".into(), json!(trash.len()));
                                }
                                _ => {
                                    record.as_object_mut().unwrap().insert("pointerError".into(), json!("malformed index"));
                                    failed += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        entries
    };

    let mut shadowed_index: Vec<String> = Vec::new();
    let mut failed_entries: Vec<Value> = Vec::new();
    for (key, entry) in &index_entries {
        if is_reserved_key(key) {
            continue;
        }
        if is_present(key) {
            shadowed_index.push(key.to_string());
            continue;
        }
        let value = match entry {
            EntryKind::Large(id) => read_cold(id.clone()),
            EntryKind::Json(text) => serde_json::from_str(text.as_str()).ok(),
        };
        match value {
            Some(value) => {
                assign.push((key.to_string(), value));
                assigned.push(key.to_string());
            }
            None => {
                failed_entries.push(match entry {
                    EntryKind::Large(id) => json!({ "k": key, "l": id }),
                    EntryKind::Json(_) => json!({ "k": key }),
                });
                failed += 1;
            }
        }
    }

    let mut legacy_failed: Map<String, Value> = Map::new();
    let mut shadowed_legacy: Vec<String> = Vec::new();
    if let (Some(_map), Some(legacy_map)) = (storage_map, storage_map.and_then(|m| m.get(LEGACY_MAP_KEY))) {
        if legacy_map.as_object().is_none() {
            record.as_object_mut().unwrap().insert("invalidLegacyMap".into(), legacy_map.clone());
            keep_record = true;
        } else {
            let legacy_pairs: Vec<(String, Value)> = legacy_map.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            for (key, id) in legacy_pairs {
                if is_reserved_key(&key) {
                    continue;
                }
                if index_entries.iter().any(|(ek, _)| ek == &key) || assigned.contains(&key) || is_present(&key) {
                    shadowed_legacy.push(key.clone());
                    continue;
                }
                let value = id.as_str().filter(|s| !s.is_empty()).and_then(|id| read_cold(id.to_string()));
                let value = match value {
                    Some(v) => Some(v),
                    None => id.as_str().filter(|s| !s.is_empty()).and_then(|id| read_cold(id.to_string())),
                };
                if value.is_none() {
                    legacy_failed.insert(key.clone(), id.clone());
                    failed += 1;
                    continue;
                }
                assign.push((key.clone(), value.unwrap()));
                assigned.push(key.to_string());
            }
        }
    }

    if !failed_entries.is_empty() {
        record.as_object_mut().unwrap().insert("failedEntries".into(), json!(failed_entries));
    }
    if !legacy_failed.is_empty() {
        record.as_object_mut().unwrap().insert("legacyFailed".into(), Value::Object(legacy_failed));
    }
    if !shadowed_index.is_empty() {
        record.as_object_mut().unwrap().insert("shadowedIndexCount".into(), json!(shadowed_index.len()));
        record.as_object_mut().unwrap().insert("shadowedIndexKeys".into(), json!(sample(&shadowed_index)));
    }
    if !shadowed_legacy.is_empty() {
        record.as_object_mut().unwrap().insert("shadowedLegacyCount".into(), json!(shadowed_legacy.len()));
        record.as_object_mut().unwrap().insert("shadowedLegacyKeys".into(), json!(sample(&shadowed_legacy)));
    }
    if failed > 0 || !shadowed_index.is_empty() || !shadowed_legacy.is_empty() {
        keep_record = true;
    }

    let restored = assign.len();
    ResolveResult {
        assign,
        record: if keep_record { Some(record) } else { None },
        restored,
        failed,
    }
}

fn sample(keys: &[String]) -> Vec<String> {
    if keys.len() > SHADOWED_SAMPLE_LIMIT {
        keys[..SHADOWED_SAMPLE_LIMIT].to_vec()
    } else {
        keys.to_vec()
    }
}

enum EntryKind {
    Large(String),
    Json(String),
}

pub fn use_map() {
    let _ = Map::<String, Value>::new();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_index_layout() {
        let storage = json!({ "_coldpluginIndex": "idx1" });
        let cold = |id: String| match id.as_str() {
            "idx1" => Some(json!({ "type": "risu-plugin-storage-index", "version": 1, "entries": [
                { "k": "a", "s": "\"x\"" },
                { "k": "b", "l": "blob-b" },
            ], "trash": [] })),
            "blob-b" => Some(json!(2)),
            _ => None,
        };
        let result = resolve_upstream_plugin_storage(&storage, &mut |id| cold(id.clone()), &|_| false, "test");
        assert_eq!(result.restored, 2);
        assert_eq!(result.assign[0], ("a".into(), json!("x")));
        assert_eq!(result.assign[1], ("b".into(), json!(2)));
    }
}