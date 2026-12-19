//! fullChatStore: chat bodies live outside the client database, keyed by
//! chaId → chatId (server.cjs chat store section).

use indexmap::IndexMap;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

const UNLISTED_CHAT_POST_TTL_MS: u64 = 10 * 60 * 1000;

pub struct ChatStore {
    inner: Mutex<Inner>,
}

struct Inner {
    /// None until the first init (fullChatStore === null in Node).
    chars: Option<IndexMap<String, IndexMap<String, Value>>>,
    unlisted: IndexMap<String, UnlistedPost>,
    pending_activations: IndexMap<String, Value>,
    reported: HashSet<(String, String)>,
}

struct UnlistedPost {
    cha_id: String,
    chat_id: String,
    at: u64,
}

pub struct ReportedUnlisted {
    pub cha_id: String,
    pub chat_id: String,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn chat_to_stub(chat: &Value) -> Value {
    if chat.is_null() {
        return chat.clone();
    }
    let Some(map) = chat.as_object() else { return chat.clone() };
    let is_stub = map.get("_stub").and_then(|v| v.as_bool()) == Some(true);
    let has_message = map.get("message").and_then(|v| v.as_array()).is_some();
    if is_stub && !has_message {
        return chat.clone();
    }
    let mut stub = serde_json::Map::new();
    stub.insert("id".into(), map.get("id").cloned().unwrap_or(Value::String(String::new())));
    stub.insert("name".into(), map.get("name").cloned().unwrap_or(Value::String(String::new())));
    stub.insert("_stub".into(), Value::Bool(true));
    for key in ["lastDate", "folderId", "modules"] {
        if let Some(value) = map.get(key) {
            stub.insert(key.into(), value.clone());
        }
    }
    Value::Object(stub)
}

pub fn strip_chats_from_db(db: &Value) -> Value {
    let Some(map) = db.as_object() else { return db.clone() };
    let Some(characters) = map.get("characters").and_then(|c| c.as_array()) else { return db.clone() };
    let mut out = map.clone();
    let stripped_characters: Vec<Value> = characters
        .iter()
        .map(|char| {
            if char.get("chats").and_then(|c| c.as_array()).is_some() {
                let mut c = char.as_object().unwrap().clone();
                c.insert(
                    "chats".into(),
                    Value::Array(char["chats"].as_array().unwrap().iter().map(chat_to_stub).collect()),
                );
                Value::Object(c)
            } else {
                char.clone()
            }
        })
        .collect();
    out.insert("characters".into(), Value::Array(stripped_characters));
    Value::Object(out)
}

pub fn merge_chat_stub_with_full_chat(stub: &Value, full: Option<&Value>) -> Value {
    let Some(full) = full else { return stub.clone() };
    let is_stub = stub.get("_stub").and_then(|v| v.as_bool()) == Some(true);
    if !is_stub {
        return full.clone();
    }
    let Some(full_obj) = full.as_object() else { return stub.clone() };
    let mut merged = full_obj.clone();
    merged.insert(
        "id".into(),
        stub
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_string()))
            .or_else(|| merged.get("id").cloned())
            .unwrap_or(Value::String(String::new())),
    );
    if let Some(name) = stub.get("name") {
        merged.insert("name".into(), name.clone());
    }
    merged.remove("_stub");
    for key in ["lastDate", "folderId", "modules"] {
        if let Some(value) = stub.get(key) {
            merged.insert(key.into(), value.clone());
        }
    }
    Value::Object(merged)
}

pub fn reassemble_full_db(store: &ChatStore, stripped: &Value) -> Value {
    let inner = lock(&store.inner);
    let Some(chars) = &inner.chars else { return stripped.clone() };
    let Some(map) = stripped.as_object() else { return stripped.clone() };
    let Some(characters) = map.get("characters").and_then(|c| c.as_array()) else { return stripped.clone() };
    let mut out = map.clone();
    let full_characters: Vec<Value> = characters
        .iter()
        .map(|char| {
            let Some(cha_id) = char.get("chaId").and_then(|c| c.as_str()) else { return char.clone() };
            let Some(chats) = char.get("chats").and_then(|c| c.as_array()) else { return char.clone() };
            let Some(char_chats) = chars.get(cha_id) else { return char.clone() };
            let mut c = char.as_object().unwrap().clone();
            c.insert(
                "chats".into(),
                Value::Array(
                    chats
                        .iter()
                        .map(|chat| {
                            if chat.get("_stub").and_then(|v| v.as_bool()) == Some(true) {
                                if let Some(id) = chat.get("id").and_then(|v| v.as_str()) {
                                    return merge_chat_stub_with_full_chat(chat, char_chats.get(id));
                                }
                            }
                            chat.clone()
                        })
                        .collect(),
                ),
            );
            Value::Object(c)
        })
        .collect();
    out.insert("characters".into(), Value::Array(full_characters));
    Value::Object(out)
}

pub fn is_chat_listed(db: Option<&Value>, cha_id: &str, chat_id: &str) -> bool {
    let Some(characters) = db.and_then(|d| d.get("characters")).and_then(|c| c.as_array()) else { return false };
    characters.iter().any(|c| {
        c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id)
            && c.get("chats").and_then(|v| v.as_array()).map(|chats| {
                chats.iter().any(|chat| chat.get("id").and_then(|v| v.as_str()) == Some(chat_id))
            }).unwrap_or(false)
    })
}

pub struct ArchivedStub {
    pub cha_id: String,
    pub archived_at: Value,
}

fn archived_stubs_of(db: &Value) -> Vec<ArchivedStub> {
    let Some(entries) = db.get("nodeOnlyArchivedCharacters").and_then(|a| a.as_array()) else { return Vec::new() };
    entries
        .iter()
        .filter_map(|s| {
            let cha_id = s.get("chaId").and_then(|v| v.as_str())?.to_string();
            Some(ArchivedStub { cha_id, archived_at: s.get("archivedAt").cloned().unwrap_or(Value::Null) })
        })
        .collect()
}

impl ChatStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                chars: None,
                unlisted: IndexMap::new(),
                pending_activations: IndexMap::new(),
                reported: HashSet::new(),
            }),
        }
    }

    pub fn is_initialized(&self) -> bool {
        lock(&self.inner).chars.is_some()
    }

    pub fn reported(&self) -> Vec<ReportedUnlisted> {
        let inner = lock(&self.inner);
        inner
            .reported
            .iter()
            .map(|(cha_id, chat_id)| ReportedUnlisted { cha_id: cha_id.clone(), chat_id: chat_id.clone() })
            .collect()
    }

    /// initChatStore(dbObj): rebuild the store, carrying unlisted posts and
    /// pending activations across. Mutates the database (hybrid _stub strip,
    /// missing chat ids).
    pub fn init_from_disk(&self, db: &mut Value) {
        // Build `fresh` without holding `self.inner` and without clearing `inner.chars`
        // so concurrent readers never observe an empty store mid-rebuild.
        let mut fresh_opt: Option<IndexMap<String, IndexMap<String, Value>>> = None;
        if db.get("characters").and_then(|c| c.as_array()).is_some() {
            let mut fresh: IndexMap<String, IndexMap<String, Value>> = IndexMap::new();
            if let Some(chars) = db.get_mut("characters").and_then(|c| c.as_array_mut()) {
                for char in chars.iter_mut() {
                    let Some(cha_id) = char.get("chaId").and_then(|v| v.as_str()).map(|s| s.to_string()) else { continue };
                    let Some(chats) = char.get_mut("chats").and_then(|c| c.as_array_mut()) else { continue };
                    let mut char_chats: IndexMap<String, Value> = IndexMap::new();
                    for chat in chats.iter_mut() {
                        let is_stub = chat.get("_stub").and_then(|v| v.as_bool()) == Some(true);
                        let has_message = chat.get("message").and_then(|v| v.as_array()).is_some();
                        if is_stub && !has_message {
                            continue;
                        }
                        if is_stub && has_message {
                            if let Some(map) = chat.as_object_mut() {
                                map.remove("_stub");
                            }
                        }
                        let mut id = chat.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        if id.is_empty() {
                            id = uuid::Uuid::new_v4().to_string();
                            if let Some(map) = chat.as_object_mut() {
                                map.insert("id".into(), Value::String(id.clone()));
                            }
                        }
                        char_chats.insert(id, chat.clone());
                    }
                    if !char_chats.is_empty() {
                        if let Some(existing) = fresh.get_mut(&cha_id) {
                            for (k, v) in char_chats {
                                existing.insert(k, v);
                            }
                        } else {
                            fresh.insert(cha_id, char_chats);
                        }
                    }
                }
            }
            fresh_opt = Some(fresh);
        }
        let listed_chars: HashSet<String> = db
            .get("characters")
            .and_then(|c| c.as_array())
            .map(|chars| chars.iter().filter_map(|c| c.get("chaId").and_then(|v| v.as_str()).map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let archived_stubs: IndexMap<String, Value> = archived_stubs_of(db).into_iter().map(|s| (s.cha_id.clone(), s.archived_at)).collect();

        let mut inner = lock(&self.inner);
        let previous = inner.chars.take().unwrap_or_default();
        if let Some(mut fresh) = fresh_opt {
            // carryPendingActivations: an activated character's chats are
            // registered before the client's save puts it back on the list.
            if !inner.pending_activations.is_empty() {
                let kept: Vec<(String, IndexMap<String, Value>)> = inner
                    .pending_activations
                    .iter()
                    .filter(|(cha_id, archived_at)| !listed_chars.contains(*cha_id) && archived_stubs.get(*cha_id) == Some(*archived_at))
                    .filter_map(|(cha_id, _)| previous.get(cha_id).map(|chats| (cha_id.clone(), chats.clone())))
                    .collect();
                for (cha_id, chats) in kept {
                    fresh.insert(cha_id, chats);
                }
            }
            inner.chars = Some(fresh);
        }
        // carryUnlistedChatPosts
        if !inner.unlisted.is_empty() {
            let now = now_ms();
            let mut carry: IndexMap<String, (Value, u64)> = IndexMap::new();
            let keys: Vec<String> = inner.unlisted.keys().cloned().collect();
            for key in keys {
                let (cha_id, chat_id, at) = {
                    let post = &inner.unlisted[&key];
                    (post.cha_id.clone(), post.chat_id.clone(), post.at)
                };
                if now.saturating_sub(at) > UNLISTED_CHAT_POST_TTL_MS || is_chat_listed(Some(db), &cha_id, &chat_id) {
                    inner.unlisted.shift_remove(&key);
                    continue;
                }
                let body = previous.get(&cha_id).and_then(|chats| chats.get(&chat_id)).cloned();
                if body.is_none() || archived_stubs.contains_key(&cha_id) {
                    continue;
                }
                carry.insert(key, (body.unwrap(), at));
            }
            for (key, (body, _at)) in carry {
                let post = inner.unlisted.get(&key).unwrap();
                let cha_id = post.cha_id.clone();
                let chat_id = post.chat_id.clone();
                inner
                    .chars
                    .get_or_insert_with(IndexMap::new)
                    .entry(cha_id)
                    .or_default()
                    .insert(chat_id, body);
            }
        }
        // forgetListedChatPosts
        inner.unlisted.retain(|_, post| !is_chat_listed(Some(db), &post.cha_id, &post.chat_id));
    }

    pub fn record_chat_post(&self, db: Option<&Value>, cha_id: &str, chat_id: &str) {
        if is_chat_listed(db, cha_id, chat_id) {
            return;
        }
        let mut inner = lock(&self.inner);
        let key = format!("{cha_id}\0{chat_id}");
        if !inner.unlisted.contains_key(&key) {
            while inner.unlisted.len() >= 4096 {
                inner.unlisted.shift_remove_index(0);
            }
        }
        inner.unlisted.insert(
            key,
            UnlistedPost { cha_id: cha_id.to_string(), chat_id: chat_id.to_string(), at: now_ms() },
        );
    }

    pub fn forget_listed_chat_posts(&self, db: &Value) {
        let mut inner = lock(&self.inner);
        inner.unlisted.retain(|_, post| !is_chat_listed(Some(db), &post.cha_id, &post.chat_id));
    }

    /// Archive moves the character's chats into its row: the store stops
    /// tracking them (node's scan counts live chars from the store only).
    pub fn forget_character(&self, cha_id: &str) {
        let mut inner = lock(&self.inner);
        if let Some(chars) = &mut inner.chars {
            chars.shift_remove(cha_id);
        }
        inner.unlisted.retain(|_, post| post.cha_id != cha_id);
    }

    pub fn store_chat(&self, cha_id: &str, chat_id: &str, chat: Value) {
        let mut inner = lock(&self.inner);
        inner
            .chars
            .get_or_insert_with(IndexMap::new)
            .entry(cha_id.to_string())
            .or_default()
            .insert(chat_id.to_string(), chat);
    }

    pub fn get_chat(&self, cha_id: &str, chat_id: &str) -> Option<Value> {
        let inner = lock(&self.inner);
        inner.chars.as_ref().and_then(|chars| chars.get(cha_id)).and_then(|chats| chats.get(chat_id)).cloned()
    }

    pub fn chats_of(&self, cha_id: &str) -> Option<IndexMap<String, Value>> {
        let inner = lock(&self.inner);
        inner.chars.as_ref().and_then(|chars| chars.get(cha_id)).cloned()
    }

    pub fn chats_bytes_of(&self, cha_id: &str) -> u64 {
        struct CountingWriter(u64);
        impl std::io::Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.saturating_add(buf.len() as u64);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let inner = lock(&self.inner);
        let Some(char_chats) = inner.chars.as_ref().and_then(|chars| chars.get(cha_id)) else {
            return 0;
        };
        let mut total = 0u64;
        for chat in char_chats.values() {
            let mut cw = CountingWriter(0);
            if serde_json::to_writer(&mut cw, chat).is_ok() {
                total = total.saturating_add(cw.0);
            }
        }
        total
    }

    pub fn set_chat(&self, cha_id: &str, chat_id: &str, chat: Value) {
        self.store_chat(cha_id, chat_id, chat);
    }

    pub fn remember_activation(&self, cha_id: &str, archived_at: Value) {
        let mut inner = lock(&self.inner);
        inner.pending_activations.insert(cha_id.to_string(), archived_at);
    }

    pub fn forget_activation(&self, cha_id: &str) {
        let mut inner = lock(&self.inner);
        inner.pending_activations.shift_remove(cha_id);
    }

    pub fn len(&self) -> usize {
        let inner = lock(&self.inner);
        inner.chars.as_ref().map(|chars| chars.len()).unwrap_or(0)
    }

    /// invalidateDbCache: the store goes with the database cache — a body
    /// kept across it would be written over whatever replaced the database.
    pub fn clear(&self) {
        let mut inner = lock(&self.inner);
        inner.chars = None;
        inner.unlisted.clear();
        inner.pending_activations.clear();
        inner.reported.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn all_chats(&self) -> Vec<(String, IndexMap<String, Value>)> {
        let inner = lock(&self.inner);
        inner
            .chars
            .as_ref()
            .map(|chars| chars.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }

    pub fn reported_once(&self, cha_id: &str, chat_id: &str) -> bool {
        let mut inner = lock(&self.inner);
        if inner.reported.len() >= 4096 {
            inner.reported.clear();
        }
        inner.reported.insert((cha_id.to_string(), chat_id.to_string()))
    }
}

impl Default for ChatStore {
    fn default() -> Self {
        Self::new()
    }
}

pub fn use_instant() {
    let _ = Instant::now();
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_strip_reassemble() {
        let db = serde_json::json!({
            "characters": [{
                "chaId": "c1",
                "chats": [
                    { "id": "a", "name": "A", "message": [{"data": "hi"}], "lastDate": 5, "modules": [1] },
                    { "id": "b", "name": "B", "_stub": true }
                ]
            }]
        });
        let store = ChatStore::new();
        let mut db2 = db.clone();
        store.init_from_disk(&mut db2);
        let stripped = strip_chats_from_db(&db2);
        assert_eq!(stripped["characters"][0]["chats"][0]["_stub"], Value::Bool(true));
        assert!(stripped["characters"][0]["chats"][0].get("message").is_none());
        assert_eq!(stripped["characters"][0]["chats"][0]["lastDate"], Value::Number(5.into()));
        let full = reassemble_full_db(&store, &stripped);
        assert_eq!(full["characters"][0]["chats"][0]["message"][0]["data"], Value::String("hi".into()));
        assert_eq!(full["characters"][0]["chats"][1]["name"], Value::String("B".into()));
        assert!(full["characters"][0]["chats"][0].get("_stub").is_none());
    }

    #[test]
    fn merge_prefers_stub_presence() {
        let full = serde_json::json!({ "id": "x", "name": "old", "folderId": 3, "modules": [1], "_stub": true });
        let stub = serde_json::json!({ "id": "x", "name": "new", "folderId": null, "_stub": true });
        let merged = merge_chat_stub_with_full_chat(&stub, Some(&full));
        assert_eq!(merged["folderId"], Value::Null);
        assert_eq!(merged["modules"], Value::Array(vec![Value::Number(1.into())]));
        assert!(merged.get("_stub").is_none());
    }

    #[test]
    fn archived_stubs_and_forget_character_unlisted_posts() {
        let store = ChatStore::new();
        assert!(!store.is_initialized());
        let mut db = serde_json::json!({
            "characters": [{ "chaId": "c1", "chats": [{ "id": "chat1", "name": "C", "message": [] }] }],
            "nodeOnlyArchivedCharacters": [{ "chaId": "c2", "archivedAt": 100 }]
        });
        store.init_from_disk(&mut db);
        assert!(store.is_initialized());
        store.record_chat_post(Some(&db), "c2", "unlisted-1");
        assert_eq!(archived_stubs_of(&db).len(), 1);
        store.forget_character("c2");
        assert!(lock(&store.inner).unlisted.is_empty());

        for i in 0..4105 {
            store.record_chat_post(Some(&db), "c1", &format!("unlisted-{i}"));
        }
        assert!(lock(&store.inner).unlisted.len() <= 4096);
        store.set_chat("c1", "unlisted-4104", serde_json::json!({ "id": "unlisted-4104", "message": [{"data": "kept"}] }));
        store.init_from_disk(&mut db);
        assert!(store.get_chat("c1", "unlisted-4104").is_some(), "unlisted chat body must survive atomic rebuild");
    }
}