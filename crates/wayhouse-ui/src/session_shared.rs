//! SSO sessions kept in the controller (`--session-store controller`, #925) so any `wayhouse-ui`
//! replica accepts a cookie another one issued, and a restart no longer signs everyone out.
//!
//! The controller record (`/ui/sessions/{sha256(id)}`, `docs/ui-data.md`) holds the role, the
//! name, the expiry and `last_seen`; the session id itself never leaves this process, only its
//! hash does. Break-glass logins (`--ui-password`, `--users-file`) stay in the instance-local
//! [`SessionStore`](crate::session::SessionStore), so a dead controller cannot lock operators out.
//!
//! Trade-offs, all deliberate:
//! - A validated session is cached for [`CACHE_TTL`]. A sign-out or revoke done on another replica
//!   therefore reaches this one up to that long later (and, with the controller down, up to
//!   [`GRACE`] more, read-only).
//! - `last_seen` is written back at most every [`TOUCH_EVERY`]. A replica that did not see the
//!   activity reads an older value, so it may end an idle session up to that long *early*, never
//!   late.
//! - With the controller unreachable, a session validated within [`CACHE_TTL`] + [`GRACE`] is still
//!   served, but as a viewer: reads work, writes do not. Anything older is refused.
//! - A sign-out the controller did not receive is remembered here until the session would have
//!   expired anyway and retried in the background; this replica refuses the cookie meanwhile, and
//!   for a minute after the controller confirms it. The list lives in memory, so a restart of this
//!   process before the controller is back loses it. Cookies this replica could not check are kept
//!   too, but in a small separate budget, so made-up ones cannot crowd out real sign-outs.
//! - A failed call to the controller is remembered for [`FAIL_MEMORY`], so a dead controller
//!   costs one timeout per window, not one per request.
//! - A follower can briefly answer 404 for a session created a moment ago on the leader, so a
//!   request that lands on another replica right after sign-in may be asked to sign in again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::role::Role;
use crate::session::Session;

/// How long a lookup answer is trusted before the controller is asked again.
pub const CACHE_TTL: Duration = Duration::from_secs(30);
/// Most often `last_seen` is written back for one session.
pub const TOUCH_EVERY: Duration = Duration::from_secs(300);
/// How long past [`CACHE_TTL`] a session is still served (read-only) while the controller is down.
pub const GRACE: Duration = Duration::from_secs(300);
/// How long a failed call keeps the controller marked down, so the next calls do not each wait.
pub const FAIL_MEMORY: Duration = Duration::from_secs(5);
/// Most sessions kept in the cache; the oldest answers go first.
const CACHE_MAX: usize = 10_000;
/// Most sign-outs kept (waiting to reach the controller, or recently delivered).
const PENDING_MAX: usize = 10_000;
/// Most sign-outs kept for cookies this replica could not check against the controller.
const UNCONFIRMED_MAX: usize = 1_000;
/// How long a delivered sign-out is still refused locally.
const TOMBSTONE: Duration = Duration::from_secs(60);
/// Pause between retries of undelivered sign-outs.
const RETRY_EVERY: Duration = Duration::from_secs(10);

/// Why a session could not be started.
#[derive(Debug, PartialEq, Eq)]
pub enum CreateError {
    /// The store holds only sessions of a higher role (`409`): try again later.
    Full,
    /// The controller did not take it (down, or a replica of it runs an older build).
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Sign {
    /// Not known to be a real session (the controller could not be asked).
    Unconfirmed,
    /// A real session the controller has not yet been told to end.
    Confirmed,
    /// Ended in the controller; still refused here for [`TOMBSTONE`].
    Done,
}

struct Out {
    /// Unix time this entry stops mattering (the session's expiry, or the end of the block).
    until: u64,
    state: Sign,
}

struct Cached {
    session: Session,
    expires: u64,
    last_seen: u64,
    checked: Instant,
    touched: Instant,
}

#[derive(Clone)]
struct Remote {
    http: reqwest::Client,
    base: String,
    bearer: wayhouse_http::rotating::Token,
    down_until: Arc<Mutex<Option<Instant>>>,
    fail_memory: Duration,
}

pub struct SharedSessions {
    remote: Remote,
    cap: u32,
    idle: Duration,
    /// The longest a session can live: how long an undelivered sign-out is remembered.
    max_life: Duration,
    ttl: Duration,
    grace: Duration,
    touch_every: Duration,
    retry_every: Duration,
    cache: Mutex<HashMap<String, Cached>>,
    /// Sign-outs the controller has not confirmed: record name, unix time they stop mattering.
    pending: Arc<Mutex<HashMap<String, Out>>>,
    retrying: Arc<AtomicBool>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Session ids are 64 lowercase hex characters; anything else cannot be one of ours, so it never
/// costs a call to the controller.
fn plausible(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The record's name: the SHA-256 of the cookie value in lowercase hex.
fn name_of(id: &str) -> String {
    Sha256::digest(id.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn role_str(r: Role) -> &'static str {
    match r {
        Role::Viewer => "viewer",
        Role::Operator => "operator",
        Role::Admin => "admin",
    }
}

fn parse_role(s: &str) -> Option<Role> {
    match s {
        "viewer" => Some(Role::Viewer),
        "operator" => Some(Role::Operator),
        "admin" => Some(Role::Admin),
        _ => None,
    }
}

impl Remote {
    fn is_down(&self) -> bool {
        self.down_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|t| t > Instant::now())
    }

    fn request(
        &self,
        method: reqwest::Method,
        name: &str,
        suffix: &str,
    ) -> reqwest::RequestBuilder {
        let url = format!("{}/ui/sessions/{name}{suffix}", self.base);
        let req = self
            .http
            .request(method, url)
            .timeout(Duration::from_secs(5));
        self.with_bearer(req)
    }

    fn with_bearer(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.bearer {
            Some(b) => req.bearer_auth(b.signing()),
            None => req,
        }
    }

    /// Sends one call. `None` when the controller is marked down (nothing is sent) or the call
    /// failed or got a `5xx`; either way it stays marked down for [`FAIL_MEMORY`].
    async fn send(&self, req: reqwest::RequestBuilder) -> Option<reqwest::Response> {
        if self.is_down() {
            return None;
        }
        let failed = |why: &dyn std::fmt::Display| {
            tracing::warn!(error = %why, "session store unreachable");
            *self
                .down_until
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now() + self.fail_memory);
        };
        match req.send().await {
            Ok(r) if r.status().is_server_error() => {
                failed(&r.status());
                None
            }
            Ok(r) => Some(r),
            Err(e) => {
                failed(&wayhouse_http::error_chain(&e));
                None
            }
        }
    }
}

impl SharedSessions {
    /// `base` is the controller's URL without a trailing path; `cap`, `idle` and `max_life` come
    /// from `--max-sessions`, `--session-idle-timeout-secs` and `--session-max-age-secs`.
    pub fn new(
        http: reqwest::Client,
        base: String,
        bearer: wayhouse_http::rotating::Token,
        cap: usize,
        idle: Duration,
        max_life: Duration,
    ) -> Self {
        SharedSessions {
            remote: Remote {
                http,
                base,
                bearer,
                down_until: Arc::new(Mutex::new(None)),
                fail_memory: FAIL_MEMORY,
            },
            cap: u32::try_from(cap.max(1)).unwrap_or(u32::MAX),
            idle,
            max_life,
            ttl: CACHE_TTL,
            grace: GRACE,
            touch_every: TOUCH_EVERY,
            retry_every: RETRY_EVERY,
            cache: Mutex::new(HashMap::new()),
            pending: Arc::new(Mutex::new(HashMap::new())),
            retrying: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Shorter clocks for tests: how long an answer is trusted, how long past that it is served
    /// while the controller is down, and how often `last_seen` is written back.
    #[doc(hidden)]
    #[must_use]
    pub fn with_timing(mut self, ttl: Duration, grace: Duration, touch_every: Duration) -> Self {
        self.ttl = ttl;
        self.grace = grace;
        self.touch_every = touch_every;
        self
    }

    /// Tests: how long a failed call keeps the controller marked down, and the pause between
    /// retries of undelivered sign-outs.
    #[doc(hidden)]
    #[must_use]
    pub fn with_retry_timing(mut self, fail_memory: Duration, retry_every: Duration) -> Self {
        self.remote.fail_memory = fail_memory;
        self.retry_every = retry_every;
        self
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, Cached>> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<String, Out>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember(&self, name: String, c: Cached) {
        let mut cache = self.cache();
        if cache.len() >= CACHE_MAX && !cache.contains_key(&name) {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, e)| e.checked)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(name, c);
    }

    /// Starts a session that lives `max_age`; returns the cookie value.
    pub async fn create(&self, session: Session, max_age: Duration) -> Result<String, CreateError> {
        let info = crate::session::SsoInfo {
            provider: String::new(),
            subject: String::new(),
            sealed: None,
        };
        self.create_sso(session, max_age, info).await
    }

    /// Like [`create`](Self::create), with what the sign-in leaves behind (see `SsoInfo`).
    pub async fn create_sso(
        &self,
        session: Session,
        max_age: Duration,
        info: crate::session::SsoInfo,
    ) -> Result<String, CreateError> {
        use rand::RngCore;
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let name = name_of(&id);
        let now = unix_now();
        let expires = now + max_age.as_secs();
        let mut record = json!({
            "role": role_str(session.role),
            "created": now,
            "expires": expires,
            "last_seen": now,
        });
        if let Some(u) = &session.username {
            record["username"] = json!(u);
        }
        // `iss|sub` for the audit trail; the sealed ID token rides along as opaque data.
        record["subject"] = json!(info.subject.chars().take(512).collect::<String>());
        record["data"] = json!(json!({"p": info.provider, "t": info.sealed}).to_string());
        let req = self
            .remote
            .request(reqwest::Method::PUT, &name, &format!("?cap={}", self.cap))
            .json(&record);
        let Some(resp) = self.remote.send(req).await else {
            return Err(CreateError::Unavailable);
        };
        let status = resp.status().as_u16();
        match status {
            200..=299 => {
                let at = Instant::now();
                self.remember(
                    name,
                    Cached {
                        session,
                        expires,
                        last_seen: now,
                        checked: at,
                        touched: at,
                    },
                );
                Ok(id)
            }
            // The store's own "full of higher roles" answer says "already N records"; the same
            // status also means a replica of the controller is down or runs an older build.
            409 if resp.text().await.is_ok_and(|t| t.contains("already")) => {
                tracing::warn!("session store full of higher-role sessions");
                Err(CreateError::Full)
            }
            s => {
                tracing::warn!(
                    status = s,
                    "session store refused a new session (a controller replica may be down or older)"
                );
                Err(CreateError::Unavailable)
            }
        }
    }

    /// The live session for `id`, or `None`. `active` counts the call as activity: it moves
    /// `last_seen` forward (and writes it back when due). A socket re-check passes `false`.
    pub async fn lookup(&self, id: &str, active: bool) -> Option<Session> {
        if !plausible(id) {
            return None;
        }
        let name = name_of(id);
        let now = unix_now();
        if self.blocked(&name, now) {
            return None; // signed out here
        }
        let fresh = {
            let mut cache = self.cache();
            match cache.get_mut(&name) {
                Some(c) if now >= c.expires => {
                    cache.remove(&name);
                    return None;
                }
                // Looking idle here proves nothing: another replica may have seen the user since.
                Some(c) if c.checked.elapsed() < self.ttl && self.alive(c, now) => {
                    let s = c.session.clone();
                    let due = active && self.bump(c, now);
                    Some((s, due))
                }
                _ => None,
            }
        };
        if let Some((s, due)) = fresh {
            if due {
                self.spawn_touch(&name);
            }
            return Some(s);
        }
        self.refresh(&name, now, active).await
    }

    /// Whether a sign-out here still bars this session (and forget one that no longer does).
    fn blocked(&self, name: &str, now: u64) -> bool {
        let mut p = self.pending();
        match p.get(name) {
            Some(e) if e.until > now => true,
            Some(_) => {
                p.remove(name);
                false
            }
            None => false,
        }
    }

    /// Whether a cached entry is still inside its absolute and idle lifetimes at `now`.
    fn alive(&self, c: &Cached, now: u64) -> bool {
        now < c.expires && now.saturating_sub(c.last_seen) < self.idle.as_secs()
    }

    /// Moves the local `last_seen` forward; true when the controller is due a write-back.
    fn bump(&self, c: &mut Cached, now: u64) -> bool {
        c.last_seen = c.last_seen.max(now);
        if c.touched.elapsed() >= self.touch_every {
            c.touched = Instant::now();
            return true;
        }
        false
    }

    async fn refresh(&self, name: &str, now: u64, active: bool) -> Option<Session> {
        let answer = self
            .remote
            .send(self.remote.request(reqwest::Method::GET, name, ""))
            .await;
        match answer {
            Some(r) if r.status().is_success() => {
                let v: Value = r.json().await.ok()?;
                let session = Session {
                    role: parse_role(v["role"].as_str()?)?,
                    username: v["username"].as_str().map(str::to_owned),
                };
                let mut c = Cached {
                    session: session.clone(),
                    expires: v["expires"].as_u64()?,
                    last_seen: v["last_seen"].as_u64()?,
                    checked: Instant::now(),
                    touched: Instant::now(),
                };
                // Activity already seen on this replica outranks the stored, older `last_seen`.
                if let Some(old) = self.cache().get(name) {
                    c.last_seen = c.last_seen.max(old.last_seen);
                    c.touched = old.touched;
                }
                // A sign-out may have landed while this read was in flight: it wins.
                if !self.alive(&c, now) || self.blocked(name, now) {
                    self.cache().remove(name);
                    return None;
                }
                let due = active && self.bump(&mut c, now);
                self.remember(name.to_owned(), c);
                if due {
                    self.spawn_touch(name);
                }
                Some(session)
            }
            Some(r) if r.status() == reqwest::StatusCode::NOT_FOUND => {
                self.cache().remove(name);
                None
            }
            // Controller down, or answering something unexpected: grace, read-only.
            other => {
                if let Some(r) = other {
                    tracing::warn!(status = r.status().as_u16(), "session store answered oddly");
                }
                let mut cache = self.cache();
                let c = cache.get(name)?;
                if now >= c.expires
                    || now.saturating_sub(c.last_seen) >= self.idle.as_secs()
                    || c.checked.elapsed() >= self.ttl + self.grace
                {
                    cache.remove(name);
                    return None;
                }
                Some(Session {
                    role: c.session.role.min(Role::Viewer),
                    username: c.session.username.clone(),
                })
            }
        }
    }

    fn spawn_touch(&self, name: &str) {
        if self.remote.is_down() {
            return;
        }
        let remote = self.remote.clone();
        let name = name.to_owned();
        tokio::spawn(async move {
            let _ = remote
                .send(remote.request(reqwest::Method::POST, &name, "/touch"))
                .await;
        });
    }

    /// The SSO details kept with the record, read from the controller (a sign-out is rare enough
    /// not to cache them). `None` when it cannot be read or is not an SSO session.
    pub async fn sso_info(&self, id: &str) -> Option<crate::session::SsoInfo> {
        if !plausible(id) {
            return None;
        }
        let name = name_of(id);
        let r = self
            .remote
            .send(self.remote.request(reqwest::Method::GET, &name, ""))
            .await?;
        if !r.status().is_success() {
            return None;
        }
        let v: Value = r.json().await.ok()?;
        let data: Value = serde_json::from_str(v["data"].as_str()?).ok()?;
        Some(crate::session::SsoInfo {
            provider: data["p"].as_str()?.to_owned(),
            subject: v["subject"].as_str().unwrap_or_default().to_owned(),
            sealed: data["t"].as_str().map(str::to_owned),
        })
    }

    /// Ends every controller session signed in as `username` (`sso:alice`): how many, or `None`
    /// when the controller could not be told. Unlike [`revoke`](Self::revoke) nothing is retried,
    /// so the caller has to say it failed.
    pub async fn revoke_user(&self, username: &str) -> Option<usize> {
        let req = self
            .remote
            .with_bearer(
                self.remote
                    .http
                    .delete(format!("{}/ui/sessions", self.remote.base)),
            )
            .query(&[("username", username)])
            // One write per session; longer than the other calls.
            .timeout(Duration::from_secs(60));
        let resp = self.remote.send(req).await;
        // Dropped after the call. A lookup still in flight, or answered by a lagging controller
        // replica, can cache one again for up to the TTL (about 30 seconds), here too.
        self.cache()
            .retain(|_, c| c.session.username.as_deref() != Some(username));
        let resp = resp?;
        if !resp.status().is_success() {
            tracing::warn!(
                status = resp.status().as_u16(),
                "session store did not end sessions"
            );
            return None;
        }
        let n = resp.json::<Value>().await.ok()?["ended"].as_u64()?;
        Some(usize::try_from(n).unwrap_or(usize::MAX))
    }

    /// Ends the session now. This replica refuses the cookie from here on, even if the controller
    /// cannot be told: an undelivered sign-out is kept and retried (see the module docs).
    pub async fn revoke(&self, id: &str) {
        if !plausible(id) {
            return;
        }
        let name = name_of(id);
        let now = unix_now();
        let known = self.cache().remove(&name);
        let (until, state) = match known {
            Some(c) => (c.expires, Sign::Confirmed),
            None => {
                // Not seen here: ask first, so a made-up cookie costs a read, not a logged write.
                match self
                    .remote
                    .send(self.remote.request(reqwest::Method::GET, &name, ""))
                    .await
                {
                    Some(r) if r.status() == reqwest::StatusCode::NOT_FOUND => return,
                    Some(r) if r.status().is_success() => {
                        let v: Value = r.json().await.unwrap_or(Value::Null);
                        let until = v["expires"].as_u64();
                        (
                            until.unwrap_or(now + self.max_life.as_secs()),
                            Sign::Confirmed,
                        )
                    }
                    // Cannot tell whether it is a real session: kept, but first to go when full.
                    _ => (now + self.max_life.as_secs(), Sign::Unconfirmed),
                }
            }
        };
        self.pending_insert(&name, Out { until, state });
        if !deliver(&self.remote, &self.pending, &name).await {
            self.spawn_retry();
        }
    }

    fn pending_insert(&self, name: &str, out: Out) {
        let mut p = self.pending();
        let now = unix_now();
        // Never downgrade what is already known: a second sign-out for the same cookie, made
        // while the controller is unreachable, must not turn a confirmed entry into a droppable one.
        if p.get(name).is_some_and(|e| e.state >= out.state) {
            return;
        }
        if p.len() >= PENDING_MAX {
            p.retain(|_, e| e.until > now);
        }
        if out.state == Sign::Unconfirmed {
            // Made-up cookies must not push out real sign-outs: a few unconfirmed ones are kept,
            // and the oldest unconfirmed one makes room.
            let unconfirmed = p.iter().filter(|(_, e)| e.state == Sign::Unconfirmed);
            if unconfirmed.clone().count() >= UNCONFIRMED_MAX {
                if let Some(old) = unconfirmed
                    .min_by_key(|(_, e)| e.until)
                    .map(|(k, _)| k.clone())
                {
                    p.remove(&old);
                }
            }
        }
        if p.len() >= PENDING_MAX {
            // Room comes from the least certain entries first: unconfirmed, then delivered ones.
            for drop in [Sign::Unconfirmed, Sign::Done] {
                if p.len() < PENDING_MAX {
                    break;
                }
                p.retain(|_, e| e.state != drop);
            }
        }
        if p.len() < PENDING_MAX {
            p.insert(name.to_owned(), out);
        } else {
            tracing::warn!("too many undelivered session sign-outs; one is not kept");
        }
    }

    /// One background task at a time retries the undelivered sign-outs until none are left.
    fn spawn_retry(&self) {
        if self.retrying.swap(true, Ordering::AcqRel) {
            return;
        }
        let remote = self.remote.clone();
        let pending = self.pending.clone();
        let flag = self.retrying.clone();
        let every = self.retry_every;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let now = unix_now();
                let names: Vec<String> = {
                    let mut p = pending.lock().unwrap_or_else(PoisonError::into_inner);
                    p.retain(|_, e| e.until > now); // an expired session needs no sign-out
                    p.iter()
                        .filter(|(_, e)| e.state != Sign::Done)
                        .map(|(k, _)| k.clone())
                        .collect()
                };
                for name in &names {
                    deliver(&remote, &pending, name).await;
                }
                let undelivered = || {
                    pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .values()
                        .any(|e| e.state != Sign::Done)
                };
                if !undelivered() {
                    flag.store(false, Ordering::Release);
                    // A sign-out may have been added between the check and the store.
                    if undelivered() && !flag.swap(true, Ordering::AcqRel) {
                        continue;
                    }
                    return;
                }
            }
        });
    }
}

/// Tries to finish one pending sign-out: an unconfirmed one is read first (a `404` drops it), a
/// confirmed one is deleted and then kept as a short block. True when nothing is left to deliver.
async fn deliver(remote: &Remote, pending: &Mutex<HashMap<String, Out>>, name: &str) -> bool {
    let lock = || pending.lock().unwrap_or_else(PoisonError::into_inner);
    let state = lock().get(name).map(|e| e.state);
    match state {
        None | Some(Sign::Done) => return true,
        Some(Sign::Unconfirmed) => {
            match remote
                .send(remote.request(reqwest::Method::GET, name, ""))
                .await
            {
                Some(r) if r.status() == reqwest::StatusCode::NOT_FOUND => {
                    lock().remove(name);
                    return true;
                }
                Some(r) if r.status().is_success() => {
                    if let Some(e) = lock().get_mut(name) {
                        e.state = Sign::Confirmed;
                    }
                }
                _ => return false,
            }
        }
        Some(Sign::Confirmed) => {}
    }
    match remote
        .send(remote.request(reqwest::Method::DELETE, name, ""))
        .await
    {
        Some(r) if r.status().is_success() || r.status() == reqwest::StatusCode::NOT_FOUND => {
            // Keep refusing it for a minute: a replica of the controller that lags could still
            // hand the record to a read.
            let block = unix_now() + TOMBSTONE.as_secs();
            if let Some(e) = lock().get_mut(name) {
                e.state = Sign::Done;
                e.until = e.until.min(block);
            }
            true
        }
        Some(r) => {
            tracing::warn!(status = r.status().as_u16(), "session sign-out refused");
            false
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::Arc;

    #[derive(Default)]
    struct Mock {
        records: HashMap<String, Value>,
        down: bool,
        full: bool,
        gets: u32,
        deletes: u32,
        del_delay_ms: u64,
        touches: u32,
        /// A `409` that is not the store's "full" answer (a replica is down or older).
        gated: bool,
        caps: Vec<String>,
    }
    type Shared = Arc<Mutex<Mock>>;

    fn lock(m: &Shared) -> std::sync::MutexGuard<'_, Mock> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn serve(m: Shared) -> String {
        async fn put(
            State(m): State<Shared>,
            Path(n): Path<String>,
            Query(q): Query<HashMap<String, String>>,
            Json(v): Json<Value>,
        ) -> (StatusCode, String) {
            let mut g = lock(&m);
            if g.down {
                return (StatusCode::SERVICE_UNAVAILABLE, String::new());
            }
            g.caps.push(q.get("cap").cloned().unwrap_or_default());
            if g.full {
                return (
                    StatusCode::CONFLICT,
                    "already 50 records of this kind".into(),
                );
            }
            if g.gated {
                return (StatusCode::CONFLICT, "a node runs an older build".into());
            }
            g.records.insert(n, v);
            (StatusCode::NO_CONTENT, String::new())
        }
        async fn read(State(m): State<Shared>, Path(n): Path<String>) -> (StatusCode, Json<Value>) {
            let mut g = lock(&m);
            g.gets += 1;
            if g.down {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null));
            }
            match g.records.get(&n) {
                Some(v) => (StatusCode::OK, Json(v.clone())),
                None => (StatusCode::NOT_FOUND, Json(Value::Null)),
            }
        }
        async fn del(State(m): State<Shared>, Path(n): Path<String>) -> StatusCode {
            let delay = lock(&m).del_delay_ms;
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let mut g = lock(&m);
            g.deletes += 1;
            if g.down {
                return StatusCode::SERVICE_UNAVAILABLE;
            }
            g.records.remove(&n);
            StatusCode::NO_CONTENT
        }
        async fn touch(State(m): State<Shared>, Path(n): Path<String>) -> StatusCode {
            let mut g = lock(&m);
            g.touches += 1;
            let now = unix_now();
            match g.records.get_mut(&n) {
                Some(v) => {
                    v["last_seen"] = now.into();
                    StatusCode::NO_CONTENT
                }
                None => StatusCode::NOT_FOUND,
            }
        }
        async fn del_user(
            State(m): State<Shared>,
            Query(q): Query<HashMap<String, String>>,
        ) -> (StatusCode, Json<Value>) {
            let mut g = lock(&m);
            if g.down {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null));
            }
            let before = g.records.len();
            g.records
                .retain(|_, v| v["username"].as_str() != q.get("username").map(String::as_str));
            let ended = before - g.records.len();
            (StatusCode::OK, Json(json!({ "ended": ended })))
        }
        let app = Router::new()
            .route("/ui/sessions", axum::routing::delete(del_user))
            .route("/ui/sessions/{name}", get(read).put(put).delete(del))
            .route("/ui/sessions/{name}/touch", post(touch))
            .with_state(m);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn replica(base: &str) -> SharedSessions {
        SharedSessions::new(
            reqwest::Client::new(),
            base.to_owned(),
            None,
            50,
            Duration::from_secs(1800),
            DAY,
        )
    }

    fn admin() -> Session {
        Session {
            role: Role::Admin,
            username: Some("sso:alice".into()),
        }
    }

    const DAY: Duration = Duration::from_secs(86_400);

    #[tokio::test]
    async fn ending_a_persons_sessions_reaches_the_store_and_this_replicas_cache() {
        let mock = Shared::default();
        let store = replica(&serve(mock.clone()).await);
        let id = store.create(admin(), DAY).await.unwrap();
        assert!(store.lookup(&id, true).await.is_some());
        assert_eq!(store.revoke_user("sso:alice").await, Some(1));
        assert!(store.lookup(&id, true).await.is_none(), "still cached");
        lock(&mock).down = true;
        assert_eq!(store.revoke_user("sso:alice").await, None);
    }

    #[tokio::test]
    async fn a_session_is_kept_by_hash_and_served_from_the_cache() {
        let m = Shared::default();
        let a = replica(&serve(m.clone()).await);
        let id = a.create(admin(), DAY).await.unwrap();
        {
            let g = lock(&m);
            let (name, rec) = g.records.iter().next().unwrap();
            assert_eq!(name.len(), 64);
            assert!(!name.contains(&id) && !rec.to_string().contains(&id));
            assert_eq!(rec["role"], "admin");
            assert_eq!(g.caps, ["50"], "the cap travels with the create");
        }
        let s = a.lookup(&id, true).await.unwrap();
        assert_eq!(
            (s.role, s.username.as_deref()),
            (Role::Admin, Some("sso:alice"))
        );
        assert_eq!(lock(&m).gets, 0, "inside the cache window nothing is asked");
    }

    #[tokio::test]
    async fn another_replica_accepts_the_cookie() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let (a, b) = (replica(&base), replica(&base));
        let id = a.create(admin(), DAY).await.unwrap();
        assert_eq!(b.lookup(&id, true).await.unwrap().role, Role::Admin);
        assert_eq!(lock(&m).gets, 1);
        assert!(b.lookup("0".repeat(64).as_str(), true).await.is_none());
    }

    #[tokio::test]
    async fn a_revoke_reaches_another_replica_once_its_cache_lapses() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let a = replica(&base);
        let b = replica(&base).with_timing(Duration::ZERO, GRACE, TOUCH_EVERY);
        let id = a.create(admin(), DAY).await.unwrap();
        assert!(b.lookup(&id, true).await.is_some());
        a.revoke(&id).await;
        assert!(lock(&m).records.is_empty());
        assert!(a.lookup(&id, true).await.is_none(), "gone here at once");
        assert!(
            b.lookup(&id, true).await.is_none(),
            "gone there on the next check"
        );
    }

    #[tokio::test]
    async fn a_down_controller_serves_a_known_session_read_only_for_a_while() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let a = replica(&base).with_timing(Duration::ZERO, Duration::from_millis(300), TOUCH_EVERY);
        let id = a.create(admin(), DAY).await.unwrap();
        lock(&m).down = true;
        let s = a.lookup(&id, true).await.unwrap();
        assert_eq!(s.role, Role::Viewer, "an admin is held to reading");
        assert_eq!(s.username.as_deref(), Some("sso:alice"));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(a.lookup(&id, true).await.is_none(), "grace is over");
        let never_seen = replica(&base);
        assert!(
            never_seen.lookup(&id, true).await.is_none(),
            "unknown and unreachable: no"
        );
    }

    #[tokio::test]
    async fn expired_and_idle_sessions_are_refused() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let a = replica(&base);
        let (n1, n2) = ("1".repeat(64), "2".repeat(64));
        let now = unix_now();
        let rec = |expires: u64, seen: u64| json!({"role":"admin","created":now,"expires":expires,"last_seen":seen});
        lock(&m).records.insert(n1, rec(now - 1, now));
        lock(&m).records.insert(n2, rec(now + 999, now - 4000));
        // The ids hash to these names only by construction below, so go through `refresh` directly.
        assert!(
            a.refresh(&"1".repeat(64), now, true).await.is_none(),
            "past expiry"
        );
        assert!(
            a.refresh(&"2".repeat(64), now, true).await.is_none(),
            "idle too long"
        );
    }

    #[tokio::test]
    async fn a_full_store_and_an_unreachable_one_refuse_the_sign_in() {
        let m = Shared::default();
        let a = replica(&serve(m.clone()).await);
        lock(&m).full = true;
        assert_eq!(a.create(admin(), DAY).await, Err(CreateError::Full));
        lock(&m).full = false;
        lock(&m).down = true;
        assert_eq!(a.create(admin(), DAY).await, Err(CreateError::Unavailable));
        let gone = replica("http://127.0.0.1:1");
        assert_eq!(
            gone.create(admin(), DAY).await,
            Err(CreateError::Unavailable)
        );
    }

    #[tokio::test]
    async fn last_seen_is_written_back_only_when_due() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let a = replica(&base);
        let id = a.create(admin(), DAY).await.unwrap();
        for _ in 0..5 {
            a.lookup(&id, true).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(lock(&m).touches, 0, "not due yet");
        let b = replica(&base).with_timing(CACHE_TTL, GRACE, Duration::ZERO);
        let id2 = b.create(admin(), DAY).await.unwrap();
        b.lookup(&id2, false).await.unwrap();
        b.lookup(&id2, true).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            lock(&m).touches,
            1,
            "an activity lookup that is due writes back, a peek does not"
        );
    }

    #[tokio::test]
    async fn the_store_reads_local_first_and_ends_a_session_everywhere() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let limits = crate::session::SessionLimits::default();
        let store = crate::session::SessionStore::with_limits(limits).with_shared(replica(&base));
        let local = store.create(Session {
            role: Role::Viewer,
            username: None,
        });
        let sso = store
            .start_sso(
                admin(),
                DAY,
                crate::session::SsoInfo {
                    provider: String::new(),
                    subject: String::new(),
                    sealed: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(store.lookup(&local).await.unwrap().role, Role::Viewer);
        assert_eq!(store.lookup(&sso).await.unwrap().role, Role::Admin);
        assert_eq!(lock(&m).records.len(), 1, "only the SSO session is shared");
        store.revoke_any(&sso).await;
        store.revoke_any(&local).await;
        assert!(store.lookup(&sso).await.is_none() && store.lookup(&local).await.is_none());
        assert!(!store.is_live_any(&sso).await);
    }

    fn quick(base: &str) -> SharedSessions {
        replica(base)
            .with_timing(Duration::ZERO, Duration::from_secs(60), TOUCH_EVERY)
            .with_retry_timing(Duration::ZERO, Duration::from_millis(50))
    }

    #[tokio::test]
    async fn a_sign_out_during_an_outage_is_kept_and_delivered_later() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let a = quick(&base);
        let id = a.create(admin(), DAY).await.unwrap();
        lock(&m).down = true;
        a.revoke(&id).await;
        assert!(
            a.lookup(&id, true).await.is_none(),
            "refused at once, controller or not"
        );
        lock(&m).down = false;
        // The retry task removes the record without any further request from the browser.
        for _ in 0..40 {
            if lock(&m).records.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            lock(&m).records.is_empty(),
            "the controller was told in the end"
        );
        assert!(a.lookup(&id, true).await.is_none());
        let other = quick(&base);
        assert!(
            other.lookup(&id, true).await.is_none(),
            "and nobody can bring it back"
        );
    }

    #[tokio::test]
    async fn a_pending_sign_out_beats_a_read_already_in_flight() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let a = quick(&base);
        let id = a.create(admin(), DAY).await.unwrap();
        a.pending().insert(
            name_of(&id),
            Out {
                until: unix_now() + 1000,
                state: Sign::Confirmed,
            },
        );
        // The record is still in the controller; the pending sign-out still wins.
        assert!(a.lookup(&id, true).await.is_none());
        assert!(a.refresh(&name_of(&id), unix_now(), true).await.is_none());
        assert!(
            a.cache().get(&name_of(&id)).is_none(),
            "and nothing is cached"
        );
    }

    #[tokio::test]
    async fn signing_out_a_made_up_cookie_writes_nothing() {
        let m = Shared::default();
        let a = quick(&serve(m.clone()).await);
        a.revoke("not-a-session-id").await;
        a.revoke(&"ab".repeat(32)).await;
        let g = lock(&m);
        assert_eq!(
            g.deletes, 0,
            "no logged write for a cookie that is not a session"
        );
        assert_eq!(
            g.gets, 1,
            "one read for the well-formed one, none for the other"
        );
    }

    #[tokio::test]
    async fn a_session_another_replica_signed_out_is_deleted_once() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let id = quick(&base).create(admin(), DAY).await.unwrap();
        let b = quick(&base); // never saw it: asks first, then deletes
        b.revoke(&id).await;
        let g = lock(&m);
        assert!(g.records.is_empty());
        assert_eq!((g.gets, g.deletes), (1, 1));
    }

    #[tokio::test]
    async fn an_idle_looking_entry_is_checked_with_the_controller_not_refused() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let a = quick(&base);
        let id = a.create(admin(), DAY).await.unwrap();
        // Another replica saw the user: the controller's record is fresher than this cache.
        a.cache().get_mut(&name_of(&id)).unwrap().last_seen = unix_now() - 4000;
        lock(&m).records.values_mut().next().unwrap()["last_seen"] = unix_now().into();
        assert!(a.lookup(&id, true).await.is_some());
        // Idle in the controller too: now it is refused.
        a.cache().get_mut(&name_of(&id)).unwrap().last_seen = unix_now() - 4000;
        lock(&m).records.values_mut().next().unwrap()["last_seen"] = (unix_now() - 4000).into();
        assert!(a.lookup(&id, true).await.is_none());
    }

    #[tokio::test]
    async fn a_failed_call_is_remembered_so_the_next_ones_do_not_wait() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let a = replica(&base)
            .with_timing(Duration::ZERO, Duration::from_secs(60), TOUCH_EVERY)
            .with_retry_timing(Duration::from_secs(30), RETRY_EVERY);
        let id = a.create(admin(), DAY).await.unwrap();
        lock(&m).down = true;
        assert!(a.lookup(&id, true).await.is_some());
        let before = lock(&m).gets;
        for _ in 0..5 {
            assert!(a.lookup(&id, true).await.is_some(), "grace still serves it");
        }
        assert_eq!(
            lock(&m).gets,
            before,
            "no further requests while it is marked down"
        );
        assert_eq!(a.create(admin(), DAY).await, Err(CreateError::Unavailable));
    }

    #[tokio::test]
    async fn a_conflict_that_is_not_fullness_is_not_called_fullness() {
        let m = Shared::default();
        let a = quick(&serve(m.clone()).await);
        lock(&m).gated = true;
        assert_eq!(a.create(admin(), DAY).await, Err(CreateError::Unavailable));
    }

    #[tokio::test]
    async fn made_up_cookies_cannot_crowd_out_a_real_sign_out() {
        let m = Shared::default();
        let a = quick(&serve(m.clone()).await);
        let real = a.create(admin(), DAY).await.unwrap();
        lock(&m).down = true;
        for n in 0..(UNCONFIRMED_MAX + 100) {
            a.revoke(&format!("{n:064x}")).await;
        }
        let unconfirmed = |a: &SharedSessions| {
            a.pending()
                .values()
                .filter(|e| e.state == Sign::Unconfirmed)
                .count()
        };
        assert!(
            unconfirmed(&a) <= UNCONFIRMED_MAX,
            "the made-up ones are capped"
        );
        a.revoke(&real).await;
        assert!(
            a.lookup(&real, true).await.is_none(),
            "the real sign-out was kept"
        );
        assert!(a
            .pending()
            .get(&name_of(&real))
            .is_some_and(|e| e.state == Sign::Confirmed));
        // A real session this replica never cached evicts the oldest made-up one, not itself.
        let elsewhere = "cd".repeat(32);
        a.revoke(&elsewhere).await;
        assert!(a.pending().contains_key(&name_of(&elsewhere)));
        assert!(unconfirmed(&a) <= UNCONFIRMED_MAX);
    }

    #[tokio::test]
    async fn an_unconfirmed_sign_out_is_read_before_it_is_deleted() {
        let m = Shared::default();
        let a = quick(&serve(m.clone()).await);
        lock(&m).down = true;
        let ghost = "ef".repeat(32);
        a.revoke(&ghost).await; // controller down: kept unconfirmed
        assert!(a.pending().contains_key(&name_of(&ghost)));
        lock(&m).down = false;
        for _ in 0..40 {
            if a.pending().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(a.pending().is_empty(), "a 404 closes it");
        assert_eq!(
            lock(&m).deletes,
            0,
            "no replicated delete for a session that never existed"
        );
    }

    #[tokio::test]
    async fn a_browser_hanging_up_does_not_cut_the_sign_out_short() {
        let m = Shared::default();
        let base = serve(m.clone()).await;
        let limits = crate::session::SessionLimits::default();
        let store = crate::session::SessionStore::with_limits(limits).with_shared(quick(&base));
        let id = store
            .start_sso(
                admin(),
                DAY,
                crate::session::SsoInfo {
                    provider: String::new(),
                    subject: String::new(),
                    sealed: None,
                },
            )
            .await
            .unwrap();
        {
            let mut g = lock(&m);
            g.down = true;
            g.del_delay_ms = 150;
        }
        // The request is dropped while the delete is still in flight (and then fails).
        let cut = tokio::time::timeout(Duration::from_millis(20), store.revoke_any(&id)).await;
        assert!(cut.is_err(), "the caller gave up");
        tokio::time::sleep(Duration::from_millis(300)).await;
        {
            let mut g = lock(&m);
            g.down = false;
            g.del_delay_ms = 0;
        }
        for _ in 0..60 {
            if lock(&m).records.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            lock(&m).records.is_empty(),
            "the retry was still set up and delivered it"
        );
    }

    #[tokio::test]
    async fn a_delivered_sign_out_stays_refused_for_a_minute() {
        let m = Shared::default();
        let a = quick(&serve(m.clone()).await);
        let id = a.create(admin(), DAY).await.unwrap();
        a.revoke(&id).await;
        assert!(lock(&m).records.is_empty());
        // A lagging controller replica still has the record and hands it out.
        lock(&m).records.insert(
            name_of(&id),
            json!({"role":"admin","created":1,"expires":unix_now() + 9999,"last_seen":unix_now()}),
        );
        assert!(a.lookup(&id, true).await.is_none());
        assert!(a.cache().is_empty(), "and it is not cached again");
        a.pending().get_mut(&name_of(&id)).unwrap().until = unix_now() - 1;
        assert!(
            a.lookup(&id, true).await.is_some(),
            "after the block it is the controller's call"
        );
    }

    #[tokio::test]
    async fn a_second_sign_out_never_downgrades_a_confirmed_one() {
        let m = Shared::default();
        let a = quick(&serve(m.clone()).await);
        let id = a.create(admin(), DAY).await.unwrap();
        lock(&m).down = true;
        a.revoke(&id).await; // cached: confirmed, undelivered
        a.revoke(&id).await; // not cached now, controller still down: would be unconfirmed
        let st = a.pending().get(&name_of(&id)).map(|e| e.state);
        assert_eq!(st, Some(Sign::Confirmed));
    }
}
