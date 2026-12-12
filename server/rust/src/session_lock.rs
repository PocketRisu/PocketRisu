//! Cross-device single-writer session lock (session-lock.cjs).
//!
//! register/checkWrite/peek rules decide WHICH session holds the write lock;
//! boots are insertion-ordered and bounded; the active holder survives a
//! restart through the stored holder.

use crate::db::SharedDb;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const SESSION_LOCK_KEY: &str = "config/session-lock";
const MAX_TRACKED_BOOTS: usize = 1024;

pub struct SessionLock {
    inner: Arc<Mutex<Inner>>,
    /// Incremented whenever the lock goes idle; a waiter records it before
    /// waiting so an earlier idle never releases it early.
    wake: Arc<(Mutex<u64>, Condvar)>,
    db: SharedDb,
}

struct Inner {
    active: Option<Holder>,
    boots: IndexMap<String, u64>,
    claimed_from: IndexMap<String, Option<Holder>>,
    running: u32,
}

#[derive(Clone, Debug)]
pub struct Holder {
    pub id: Option<String>,
    pub last_write_at: u64,
}

pub struct WriteCheck {
    pub ok: bool,
    pub took_over: bool,
    pub passive: bool,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn stored_holder(value: &Value) -> Option<Holder> {
    let map = value.as_object()?;
    let id = match map.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(_) => return None,
    };
    let last_write_at = map.get("last_write_at").or_else(|| map.get("lastWriteAt"))?.as_u64()?;
    Some(Holder { id, last_write_at })
}

impl SessionLock {
    pub fn new(db: SharedDb) -> Arc<Self> {
        let initial = db
            .kv_get(SESSION_LOCK_KEY)
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .and_then(|v| stored_holder(&v));
        Arc::new(Self {
            inner: Arc::new(Mutex::new(Inner {
                active: initial,
                boots: IndexMap::new(),
                claimed_from: IndexMap::new(),
                running: 0,
            })),
            wake: Arc::new((Mutex::new(0u64), Condvar::new())),
            db,
        })
    }

    fn set_active(&self, next: Option<Holder>) {
        let holder = {
            let mut inner = lock(&self.inner);
            inner.active = next.clone();
            next
        };
        let value = match &holder {
            Some(h) => json!({ "id": h.id, "lastWriteAt": h.last_write_at }),
            None => json!({ "id": null, "lastWriteAt": holder_last(self) }),
        };
        let holder_value = match &holder {
            Some(h) => json!({ "id": h.id, "lastWriteAt": h.last_write_at }),
            None => json!({ "id": null }),
        };
        let _ = self.db.kv_set(SESSION_LOCK_KEY, &serde_json::to_vec(&holder_value).unwrap());
        let _ = value;
    }

    fn touch_active(&self) {
        let holder = {
            let mut inner = lock(&self.inner);
            if let Some(active) = &mut inner.active {
                active.last_write_at = now_ms();
            }
            inner.active.clone()
        };
        if let Some(h) = holder {
            let value = json!({ "id": h.id, "lastWriteAt": h.last_write_at });
            let _ = self.db.kv_set(SESSION_LOCK_KEY, &serde_json::to_vec(&value).unwrap());
        }
    }

    pub fn register(&self, id: &str, missed_writes: bool) {
        if id.is_empty() {
            return;
        }
        let adopt = {
            let mut inner = lock(&self.inner);
            inner.boots.shift_remove(id);
            inner.claimed_from.shift_remove(id);
            inner.boots.insert(id.to_string(), if missed_writes { 0 } else { now_ms() });
            while inner.boots.len() > MAX_TRACKED_BOOTS {
                inner.boots.shift_remove_index(0);
            }
            if missed_writes {
                let revoke = inner.active.as_ref().and_then(|a| a.id.as_deref()) == Some(id);
                if revoke {
                    drop(inner);
                    self.revoke_all();
                    return;
                }
                false
            } else {
                inner.active.is_none()
            }
        };
        if adopt {
            self.set_active(Some(Holder { id: Some(id.to_string()), last_write_at: now_ms() }));
        }
    }

    pub fn check_write(&self, id: &str, user_active: bool) -> WriteCheck {
        if id.is_empty() {
            return WriteCheck { ok: true, took_over: false, passive: false };
        }
        let mut inner = lock(&self.inner);
        let Some(active) = &inner.active else {
            if inner.boots.get(id) == Some(&0) {
                return WriteCheck { ok: false, took_over: false, passive: false };
            }
            inner.active = Some(Holder { id: Some(id.to_string()), last_write_at: now_ms() });
            drop(inner);
            self.set_active(Some(Holder { id: Some(id.to_string()), last_write_at: now_ms() }));
            return WriteCheck { ok: true, took_over: false, passive: false };
        };
        if active.id.as_deref() == Some(id) {
            let at = now_ms();
            inner.active.as_mut().unwrap().last_write_at = at;
            drop(inner);
            self.touch_active();
            return WriteCheck { ok: true, took_over: false, passive: false };
        }
        let boot = inner.boots.get(id).copied();
        let fresh = boot.map(|b| b > active.last_write_at).unwrap_or(false);
        if fresh && user_active {
            inner.active = Some(Holder { id: Some(id.to_string()), last_write_at: now_ms() });
            drop(inner);
            self.set_active(Some(Holder { id: Some(id.to_string()), last_write_at: now_ms() }));
            return WriteCheck { ok: true, took_over: true, passive: false };
        }
        if fresh {
            return WriteCheck { ok: true, took_over: false, passive: true };
        }
        WriteCheck { ok: false, took_over: false, passive: false }
    }

    pub fn revoke_all(&self) {
        self.set_active(Some(Holder { id: None, last_write_at: now_ms() }));
    }

    pub fn claim(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let mut inner = lock(&self.inner);
        if inner.boots.contains_key(id) {
            return false;
        }
        let replaced = inner.active.clone();
        inner.claimed_from.insert(id.to_string(), replaced);
        while inner.claimed_from.len() > MAX_TRACKED_BOOTS {
            inner.claimed_from.shift_remove_index(0);
        }
        drop(inner);
        self.set_active(Some(Holder { id: Some(id.to_string()), last_write_at: now_ms() }));
        true
    }

    pub fn unclaim(&self, id: &str) {
        let replaced = {
            let mut inner = lock(&self.inner);
            let Some(replaced) = inner.claimed_from.shift_remove(id) else { return };
            let still = inner.active.as_ref().and_then(|a| a.id.as_deref()) == Some(id);
            if still {
                inner.active = replaced.clone();
            } else {
                // A later claim replaced this one: it hands back further.
                let later: Vec<(String, Option<Holder>)> = inner
                    .claimed_from
                    .iter()
                    .filter(|(_, holder)| holder.as_ref().and_then(|h| h.id.as_deref()) == Some(id))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                for (k, _) in later {
                    inner.claimed_from.insert(k, replaced.clone());
                }
            }
            inner.active.clone()
        };
        let value = match &replaced {
            Some(h) => json!({ "id": h.id, "lastWriteAt": h.last_write_at }),
            None => json!({ "id": null }),
        };
        let _ = self.db.kv_set(SESSION_LOCK_KEY, &serde_json::to_vec(&value).unwrap());
    }

    pub fn write_started(&self) {
        lock(&self.inner).running += 1;
    }

    pub fn write_ended(&self) {
        let idle_now = {
            let mut inner = lock(&self.inner);
            if inner.running > 0 {
                inner.running -= 1;
            }
            inner.running == 0
        };
        if idle_now {
            let (mutex, condvar) = &*self.wake;
            let mut gen = mutex.lock().unwrap();
            *gen += 1;
            condvar.notify_all();
        }
    }

    pub fn is_idle(&self) -> bool {
        lock(&self.inner).running == 0
    }

    pub fn when_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (mutex, condvar) = &*self.wake;
        let mut seen = *mutex.lock().unwrap();
        loop {
            if self.is_idle() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let guard = mutex.lock().unwrap();
            if self.is_idle() {
                return true;
            }
            if *guard != seen {
                seen = *guard;
                continue;
            }
            let (woken, _) = condvar.wait_timeout(guard, left).unwrap();
            seen = *woken;
        }
    }

    pub fn active_id(&self) -> Option<String> {
        let g = lock(&self.inner); g.active.as_ref().and_then(|a| a.id.clone())
    }

    /// Side-effect-free view for the client's reload-on-return check. `stale`
    /// is the only state that forces a reload; a session with no recorded boot
    /// is `unknown`, never `stale`, so a lost registration cannot turn every
    /// focus into a reload loop.
    pub fn peek(&self, id: &str) -> &'static str {
        let inner = lock(&self.inner);
        if id.is_empty() {
            return "active";
        }
        let Some(active) = &inner.active else {
            // No holder at all: the session is free to take the lock.
            return if inner.boots.get(id) == Some(&0) { "stale" } else { "free" };
        };
        if active.id.as_deref() == Some(id) {
            return "active";
        }
        let Some(boot) = inner.boots.get(id).copied() else { return "unknown" };
        if boot > active.last_write_at {
            "fresh"
        } else {
            "stale"
        }
    }
}

fn holder_last(_lock: &SessionLock) -> u64 {
    now_ms()
}

pub fn session_write_max_ms() -> u64 {
    std::env::var("POCKETRISU_SESSION_WRITE_MAX_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(5 * 60 * 1000)
}

/// One accepted write. The cap releases it after SESSION_WRITE_MAX_MS so a
/// long write cannot hold every page boot back; the response end ends it for
/// good and, when the cap had released it, revokes the sessions.
pub struct WriteCap {
    lock: Arc<SessionLock>,
    released: Arc<AtomicU64>,
    ended: Arc<AtomicU64>,
}

impl WriteCap {
    /// `replaces_data` writes (a backup import) are never released: they
    /// replace the data outside the storage queue, so a release would let
    /// pages boot fresh and save right before the import overwrites them.
    pub fn start(lock: Arc<SessionLock>, replaces_data: bool) -> WriteCap {
        let released = Arc::new(AtomicU64::new(0));
        let ended = Arc::new(AtomicU64::new(0));
        let cap = WriteCap {
            lock: lock.clone(),
            released: released.clone(),
            ended: ended.clone(),
        };
        if !replaces_data {
            // Only share the inner Arcs with the timer thread; never clone
            // WriteCap itself or its Drop would revoke_all() when the timer exits.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(session_write_max_ms()));
                if ended.load(Ordering::Relaxed) != 0 || released.swap(1, Ordering::Relaxed) != 0 {
                    return;
                }
                lock.write_ended();
            });
        }
        cap
    }
}

impl Drop for WriteCap {
    fn drop(&mut self) {
        if self.ended.swap(1, Ordering::Relaxed) != 0 {
            return;
        }
        if self.released.load(Ordering::Relaxed) != 0 {
            self.lock.revoke_all();
        } else {
            self.lock.write_ended();
        }
    }
}

pub fn when_session_writes_idle(lock: &SessionLock, on_idle: impl FnOnce()) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !lock.is_idle() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || !lock.when_idle(left) {
            return false;
        }
    }
    on_idle();
    true
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holder_rules() {
        let dir = std::env::temp_dir().join(format!("prust-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let lock = SessionLock::new(db);
        // session-lock.test.ts: a store with no holder is `free`, not `active`.
        assert_eq!(lock.peek("a"), "free");
        lock.register("a", false);
        assert_eq!(lock.peek("a"), "active");
        assert!(lock.check_write("a", false).ok);
        // Fresh + user active takes over.
        std::thread::sleep(std::time::Duration::from_millis(3));
        lock.register("b", false);
        let result = lock.check_write("b", true);
        assert!(result.ok && result.took_over);
        assert_eq!(lock.peek("a"), "stale");
        assert_eq!(lock.peek("b"), "active");
        // Stale write rejected.
        std::thread::sleep(std::time::Duration::from_millis(3));
        lock.register("a", false);
        // a's boot is now newer: takes over passively/actively.
        let result = lock.check_write("a", true);
        assert!(result.ok);
        // Claim refuses booted ids.
        assert!(!lock.claim("a"));
        assert!(lock.claim("c"));
        assert_eq!(lock.peek("c"), "active");
    }

    /// The ladder the client's reload-on-return check reads, mirroring
    /// session-lock.test.ts.
    #[test]
    fn peek_ladder_matches_the_node_states() {
        let dir = std::env::temp_dir().join(format!("prust-lock3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let lock = SessionLock::new(db);
        assert_eq!(lock.peek("pc"), "free");
        lock.register("pc", false);
        assert!(lock.check_write("pc", false).ok);
        assert_eq!(lock.peek("pc"), "active");
        std::thread::sleep(std::time::Duration::from_millis(3));
        lock.register("phone", false);
        assert_eq!(lock.peek("phone"), "fresh");
        assert!(lock.check_write("phone", true).took_over);
        assert_eq!(lock.peek("pc"), "stale");
        assert_eq!(lock.peek(""), "active");
        // A session whose boot registration never arrived is `unknown`: judging
        // it stale would turn every focus into a reload the page cannot break.
        assert_eq!(lock.peek("never-registered"), "unknown");
        // A session that reported missed writes is frozen: it must reload
        // before it may write again.
        lock.register("old", true);
        assert_eq!(lock.peek("old"), "stale");
        assert!(!lock.check_write("old", true).ok);
        assert!(!lock.claim("old"));
        // Only a fresh boot of that session replaces the frozen registration.
        std::thread::sleep(std::time::Duration::from_millis(3));
        lock.register("old", false);
        assert!(lock.check_write("old", true).ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_block_idle() {
        let dir = std::env::temp_dir().join(format!("prust-lock2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let lock = SessionLock::new(db);
        lock.write_started();
        assert!(!lock.is_idle());
        assert!(!lock.when_idle(Duration::from_millis(10)));
        lock.write_ended();
        assert!(lock.is_idle());
        assert!(lock.when_idle(Duration::from_millis(10)));
    }
}