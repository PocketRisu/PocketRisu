//! Cross-device single-writer session lock (session-lock.cjs).
//!
//! register/checkWrite/peek rules decide WHICH session holds the write lock;
//! boots are insertion-ordered and bounded; the active holder survives a
//! restart through the stored holder.

use crate::db::SharedDb;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

const CAP_RUNNING: u8 = 0;
const CAP_RELEASED: u8 = 1;
const CAP_ENDED: u8 = 2;

pub const SESSION_LOCK_KEY: &str = "config/session-lock";
const MAX_TRACKED_BOOTS: usize = 1024;

pub struct SessionLock {
    inner: Arc<Mutex<Inner>>,
    /// Serializes SQLite writes of `SESSION_LOCK_KEY` so newer active holders
    /// are never overwritten by a slower concurrent caller.
    persist_lock: Mutex<()>,
    /// Incremented whenever the lock goes idle; a waiter records it before
    /// waiting so an earlier idle never releases it early.
    wake: Arc<(Mutex<u64>, Condvar)>,
    db: SharedDb,
}

struct Inner {
    active: Option<Holder>,
    active_seq: u64,
    last_ts: u64,
    seq: u64,
    boots: IndexMap<String, (u64, u64)>,
    claimed_from: IndexMap<String, (Option<Holder>, u64)>,
    running: u32,
}

impl Inner {
    fn tick(&mut self) -> (u64, u64) {
        let ts = now_ms().max(self.last_ts);
        self.last_ts = ts;
        self.seq = self.seq.saturating_add(1);
        (ts, self.seq)
    }

    fn is_fresh(&self, boot: (u64, u64)) -> bool {
        if boot.0 == 0 {
            return false;
        }
        let active_ts = self.active.as_ref().map(|a| a.last_write_at).unwrap_or(0);
        (boot.0, boot.1) > (active_ts, self.active_seq)
    }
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
        .unwrap_or_default()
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
        let last_ts = initial.as_ref().map(|h| h.last_write_at).unwrap_or(0);
        Arc::new(Self {
            inner: Arc::new(Mutex::new(Inner {
                active: initial,
                active_seq: 0,
                last_ts,
                seq: 0,
                boots: IndexMap::new(),
                claimed_from: IndexMap::new(),
                running: 0,
            })),
            persist_lock: Mutex::new(()),
            wake: Arc::new((Mutex::new(0u64), Condvar::new())),
            db,
        })
    }

    fn persist_active(&self) {
        let _persist = lock(&self.persist_lock);
        let holder = lock(&self.inner).active.clone();
        let holder_value = match &holder {
            Some(h) => json!({ "id": h.id, "lastWriteAt": h.last_write_at }),
            None => json!({ "id": null }),
        };
        if let Ok(bytes) = serde_json::to_vec(&holder_value) {
            let _ = self.db.kv_set(SESSION_LOCK_KEY, &bytes);
        }
    }

    fn register_locked(inner: &mut Inner, id: &str, missed_writes: bool) -> (bool, bool) {
        inner.boots.shift_remove(id);
        inner.claimed_from.shift_remove(id);
        let stamp = if missed_writes { (0, 0) } else { inner.tick() };
        inner.boots.insert(id.to_string(), stamp);
        while inner.boots.len() > MAX_TRACKED_BOOTS {
            inner.boots.shift_remove_index(0);
        }
        if missed_writes {
            let revoke = inner.active.as_ref().and_then(|a| a.id.as_deref()) == Some(id);
            if revoke {
                let (ts, seq) = inner.tick();
                inner.active = Some(Holder { id: None, last_write_at: ts });
                inner.active_seq = seq;
                return (true, true);
            }
            (false, false)
        } else if inner.active.is_none() {
            let (ts, seq) = inner.tick();
            inner.active = Some(Holder { id: Some(id.to_string()), last_write_at: ts });
            inner.active_seq = seq;
            (false, true)
        } else {
            (false, false)
        }
    }

    pub fn register(&self, id: &str, missed_writes: bool) {
        if id.is_empty() {
            return;
        }
        let (_, should_persist) = {
            let mut inner = lock(&self.inner);
            Self::register_locked(&mut inner, id, missed_writes)
        };
        if should_persist {
            self.persist_active();
        }
    }

    /// Wait up to `timeout` for all in-flight writes to finish and atomically
    /// register `id` under the `inner` lock while `running == 0`.
    pub fn register_when_idle(&self, id: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (mutex, condvar) = &*self.wake;
        let mut seen = *lock(mutex);
        loop {
            {
                let mut inner = lock(&self.inner);
                if inner.running == 0 {
                    let should_persist = if id.is_empty() {
                        false
                    } else {
                        Self::register_locked(&mut inner, id, false).1
                    };
                    drop(inner);
                    if should_persist {
                        self.persist_active();
                    }
                    return true;
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let guard = lock(mutex);
            if self.is_idle() {
                continue;
            }
            if *guard != seen {
                seen = *guard;
                continue;
            }
            let (woken, _) = condvar.wait_timeout(guard, left).unwrap_or_else(PoisonError::into_inner);
            seen = *woken;
        }
    }

    pub fn check_write(&self, id: &str, user_active: bool) -> WriteCheck {
        if id.is_empty() {
            return WriteCheck { ok: true, took_over: false, passive: false };
        }
        let (result, persist) = {
            let mut inner = lock(&self.inner);
            if inner.active.is_none() {
                if inner.boots.get(id).map(|b| b.0) == Some(0) {
                    (WriteCheck { ok: false, took_over: false, passive: false }, false)
                } else {
                    let (ts, seq) = inner.tick();
                    inner.active = Some(Holder { id: Some(id.to_string()), last_write_at: ts });
                    inner.active_seq = seq;
                    (WriteCheck { ok: true, took_over: false, passive: false }, true)
                }
            } else {
                let active_id_matches = inner.active.as_ref().and_then(|a| a.id.as_deref()) == Some(id);
                if active_id_matches {
                    let (ts, seq) = inner.tick();
                    if let Some(active) = &mut inner.active {
                        active.last_write_at = ts;
                    }
                    inner.active_seq = seq;
                    (WriteCheck { ok: true, took_over: false, passive: false }, true)
                } else {
                    let boot = inner.boots.get(id).copied();
                    let fresh = boot.map(|b| inner.is_fresh(b)).unwrap_or(false);
                    if fresh && user_active {
                        let (ts, seq) = inner.tick();
                        inner.active = Some(Holder { id: Some(id.to_string()), last_write_at: ts });
                        inner.active_seq = seq;
                        (WriteCheck { ok: true, took_over: true, passive: false }, true)
                    } else if fresh {
                        (WriteCheck { ok: true, took_over: false, passive: true }, false)
                    } else {
                        (WriteCheck { ok: false, took_over: false, passive: false }, false)
                    }
                }
            }
        };
        if persist {
            self.persist_active();
        }
        result
    }

    pub fn revoke_all(&self) {
        {
            let mut inner = lock(&self.inner);
            let (ts, seq) = inner.tick();
            inner.active = Some(Holder { id: None, last_write_at: ts });
            inner.active_seq = seq;
        }
        self.persist_active();
    }

    pub fn claim(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        {
            let mut inner = lock(&self.inner);
            if inner.boots.contains_key(id)
                || inner.claimed_from.contains_key(id)
                || inner.active.as_ref().and_then(|a| a.id.as_deref()) == Some(id)
            {
                // session-lock.cjs: a repeated claim would record the claimer as
                // its own predecessor and unclaim could never hand the lock back.
                return false;
            }
            let replaced = inner.active.clone();
            let replaced_seq = inner.active_seq;
            inner.claimed_from.insert(id.to_string(), (replaced, replaced_seq));
            while inner.claimed_from.len() > MAX_TRACKED_BOOTS {
                inner.claimed_from.shift_remove_index(0);
            }
            let (ts, seq) = inner.tick();
            inner.active = Some(Holder { id: Some(id.to_string()), last_write_at: ts });
            inner.active_seq = seq;
        }
        self.persist_active();
        true
    }

    pub fn unclaim(&self, id: &str) {
        {
            let mut inner = lock(&self.inner);
            let Some((replaced, replaced_seq)) = inner.claimed_from.shift_remove(id) else { return };
            let still = inner.active.as_ref().and_then(|a| a.id.as_deref()) == Some(id);
            if still {
                inner.active = replaced;
                inner.active_seq = replaced_seq;
            } else {
                // A later claim replaced this one: it hands back further.
                let later: Vec<String> = inner
                    .claimed_from
                    .iter()
                    .filter(|(_, (holder, _))| holder.as_ref().and_then(|h| h.id.as_deref()) == Some(id))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in later {
                    inner.claimed_from.insert(k, (replaced.clone(), replaced_seq));
                }
            }
        }
        self.persist_active();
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
            let mut gen = lock(mutex);
            *gen = gen.wrapping_add(1);
            condvar.notify_all();
        }
    }

    pub fn is_idle(&self) -> bool {
        lock(&self.inner).running == 0
    }

    pub fn when_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (mutex, condvar) = &*self.wake;
        let mut seen = *lock(mutex);
        loop {
            if self.is_idle() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let guard = lock(mutex);
            if self.is_idle() {
                return true;
            }
            if *guard != seen {
                seen = *guard;
                continue;
            }
            let (woken, _) = condvar.wait_timeout(guard, left).unwrap_or_else(PoisonError::into_inner);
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
            return if inner.boots.get(id).map(|b| b.0) == Some(0) { "stale" } else { "free" };
        };
        if active.id.as_deref() == Some(id) {
            return "active";
        }
        let Some(boot) = inner.boots.get(id).copied() else { return "unknown" };
        if inner.is_fresh(boot) {
            "fresh"
        } else {
            "stale"
        }
    }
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
    state: Arc<AtomicU8>,
    timer_abort: Option<tokio::task::AbortHandle>,
    sync_cancel: Option<Arc<(Mutex<bool>, Condvar)>>,
}

impl WriteCap {
    /// `replaces_data` writes (a backup import) are never released: they
    /// replace the data outside the storage queue, so a release would let
    /// pages boot fresh and save right before the import overwrites them.
    pub fn start(lock: Arc<SessionLock>, replaces_data: bool) -> WriteCap {
        Self::start_with_patch_lock(lock, None, replaces_data)
    }

    pub fn start_with_patch_lock(
        lock: Arc<SessionLock>,
        patch_lock: Option<Arc<tokio::sync::Mutex<()>>>,
        replaces_data: bool,
    ) -> WriteCap {
        Self::start_inner(lock, patch_lock, replaces_data, session_write_max_ms())
    }

    fn start_inner(
        lock: Arc<SessionLock>,
        patch_lock: Option<Arc<tokio::sync::Mutex<()>>>,
        replaces_data: bool,
        max_ms: u64,
    ) -> WriteCap {
        let state = Arc::new(AtomicU8::new(CAP_RUNNING));
        let mut timer_abort = None;
        let mut sync_cancel = None;
        if !replaces_data {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let state_c = state.clone();
                let lock_c = lock.clone();
                let handle = rt.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(max_ms)).await;
                    if let Some(pl) = patch_lock {
                        let _guard = pl.lock().await;
                        if state_c
                            .compare_exchange(CAP_RUNNING, CAP_RELEASED, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            lock_c.write_ended();
                        }
                    } else if state_c
                        .compare_exchange(CAP_RUNNING, CAP_RELEASED, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        lock_c.write_ended();
                    }
                });
                timer_abort = Some(handle.abort_handle());
            } else {
                let cancel = Arc::new((Mutex::new(false), Condvar::new()));
                sync_cancel = Some(cancel.clone());
                let state_c = state.clone();
                let lock_c = lock.clone();
                std::thread::spawn(move || {
                    let (mtx, cvar) = &*cancel;
                    let mut cancelled = self::lock(mtx);
                    let deadline = Instant::now() + Duration::from_millis(max_ms);
                    while !*cancelled {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        let (next, _) = cvar.wait_timeout(cancelled, left).unwrap_or_else(PoisonError::into_inner);
                        cancelled = next;
                    }
                    if *cancelled {
                        return;
                    }
                    drop(cancelled);
                    if let Some(pl) = patch_lock {
                        let _guard = pl.blocking_lock();
                        if state_c
                            .compare_exchange(CAP_RUNNING, CAP_RELEASED, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            lock_c.write_ended();
                        }
                    } else if state_c
                        .compare_exchange(CAP_RUNNING, CAP_RELEASED, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        lock_c.write_ended();
                    }
                });
            }
        }
        WriteCap { lock, state, timer_abort, sync_cancel }
    }
}

impl Drop for WriteCap {
    fn drop(&mut self) {
        if let Some(handle) = self.timer_abort.take() {
            handle.abort();
        }
        if let Some(cancel) = self.sync_cancel.take() {
            let (mtx, cvar) = &*cancel;
            *lock(mtx) = true;
            cvar.notify_all();
        }
        let prev = self.state.swap(CAP_ENDED, Ordering::AcqRel);
        match prev {
            CAP_RELEASED => self.lock.revoke_all(),
            CAP_RUNNING => self.lock.write_ended(),
            _ => {}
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_cap_cancels_timer_on_drop_and_releases_on_timeout() {
        let dir = std::env::temp_dir().join(format!("prust-cap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let lock = SessionLock::new(db);
        lock.register("tab-1", false);
        assert_eq!(lock.peek("tab-1"), "active");

        // Rapid create/drop inside Tokio runtime must not spawn OS threads or leak timers.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            for _ in 0..100 {
                lock.write_started();
                let _cap = WriteCap::start(lock.clone(), false);
            }
            assert!(lock.is_idle());
        });

        // Short timeout releases write while cap lives, then revokes holder on drop.
        rt.block_on(async {
            lock.write_started();
            let cap = WriteCap::start_inner(lock.clone(), None, false, 30);
            assert!(!lock.is_idle());
            tokio::time::sleep(Duration::from_millis(90)).await;
            assert!(lock.is_idle(), "cap timer must release the write on expiry");
            assert_eq!(lock.peek("tab-1"), "active");
            drop(cap);
            assert_ne!(lock.peek("tab-1"), "active", "dropping released cap must revoke holder");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_millisecond_events_preserve_strict_order() {
        let dir = std::env::temp_dir().join(format!("prust-lock-seq-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let lock = SessionLock::new(db);
        lock.register("a", false);
        lock.revoke_all();
        lock.register("b", false);
        assert_eq!(lock.peek("a"), "stale");
        assert_eq!(lock.peek("b"), "fresh");
        let takeover = lock.check_write("b", true);
        assert!(takeover.ok && takeover.took_over);
        assert_eq!(lock.peek("b"), "active");
        lock.register("c", false);
        assert_eq!(lock.peek("c"), "fresh");
        let _ = std::fs::remove_dir_all(&dir);
    }
}