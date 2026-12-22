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
//!   therefore reaches this one up to that long later.
//! - `last_seen` is written back at most every [`TOUCH_EVERY`], so the idle timeout is exact on the
//!   replica the user is on and up to that long late on the others.
//! - With the controller unreachable, a session validated within [`GRACE`] is still served, but
//!   as a viewer: reads work, writes do not. Anything older is refused.
//! - A follower can briefly answer 404 for a session created a moment ago on the leader; the
//!   first lookup after sign-in is retried once for that reason.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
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
/// Most sessions kept in the cache; the oldest answers go first.
const CACHE_MAX: usize = 10_000;

/// Why a session could not be started.
#[derive(Debug, PartialEq, Eq)]
pub enum CreateError {
    /// The store holds only sessions of a higher role (`409`): try again later.
    Full,
    /// The controller did not take it.
    Unavailable,
}

struct Cached {
    session: Session,
    expires: u64,
    last_seen: u64,
    checked: Instant,
    touched: Instant,
}

pub struct SharedSessions {
    http: reqwest::Client,
    base: String,
    bearer: Option<String>,
    cap: u32,
    idle: Duration,
    ttl: Duration,
    grace: Duration,
    touch_every: Duration,
    cache: Mutex<HashMap<String, Cached>>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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

impl SharedSessions {
    /// `base` is the controller's URL without a trailing path; `cap` and `idle` come from
    /// `--max-sessions` and `--session-idle-timeout-secs`.
    pub fn new(
        http: reqwest::Client,
        base: String,
        bearer: Option<String>,
        cap: usize,
        idle: Duration,
    ) -> Self {
        SharedSessions {
            http,
            base,
            bearer,
            cap: u32::try_from(cap.max(1)).unwrap_or(u32::MAX),
            idle,
            ttl: CACHE_TTL,
            grace: GRACE,
            touch_every: TOUCH_EVERY,
            cache: Mutex::new(HashMap::new()),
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
        match &self.bearer {
            Some(b) => req.bearer_auth(b),
            None => req,
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, Cached>> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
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
        let resp = self
            .request(reqwest::Method::PUT, &name, &format!("?cap={}", self.cap))
            .json(&record)
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(error = %wayhouse_http::error_chain(&e), "session store unreachable");
                CreateError::Unavailable
            })?;
        match resp.status().as_u16() {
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
            409 => Err(CreateError::Full),
            s => {
                tracing::warn!(status = s, "session store refused a new session");
                Err(CreateError::Unavailable)
            }
        }
    }

    /// The live session for `id`, or `None`. `active` counts the call as activity: it moves
    /// `last_seen` forward (and writes it back when due). A socket re-check passes `false`.
    pub async fn lookup(&self, id: &str, active: bool) -> Option<Session> {
        let name = name_of(id);
        let now = unix_now();
        let fresh = {
            let mut cache = self.cache();
            match cache.get_mut(&name) {
                Some(c) if !self.alive(c, now) => {
                    cache.remove(&name);
                    return None;
                }
                Some(c) if c.checked.elapsed() < self.ttl => {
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
        let mut answer = self.request(reqwest::Method::GET, name, "").send().await;
        // A follower can lag the leader by a moment right after sign-in.
        if matches!(&answer, Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND)
            && self.cache().contains_key(name)
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
            answer = self.request(reqwest::Method::GET, name, "").send().await;
        }
        match answer {
            Ok(r) if r.status().is_success() => {
                let v: Value = r.json().await.ok()?;
                let session = Session {
                    role: parse_role(v["role"].as_str()?)?,
                    username: v["username"].as_str().map(str::to_owned),
                };
                let expires = v["expires"].as_u64()?;
                let seen = v["last_seen"].as_u64()?;
                let mut c = Cached {
                    session: session.clone(),
                    expires,
                    last_seen: seen,
                    checked: Instant::now(),
                    touched: Instant::now(),
                };
                // Activity already seen on this replica outranks the stored, older `last_seen`.
                if let Some(old) = self.cache().get(name) {
                    c.last_seen = c.last_seen.max(old.last_seen);
                    c.touched = old.touched;
                }
                if !self.alive(&c, now) {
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
            Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => {
                self.cache().remove(name);
                None
            }
            // Controller down, or answering something unexpected: grace, read-only.
            other => {
                match other {
                    Ok(r) => {
                        tracing::warn!(status = r.status().as_u16(), "session store answered oddly")
                    }
                    Err(e) => {
                        tracing::warn!(error = %wayhouse_http::error_chain(&e), "session store unreachable")
                    }
                }
                let mut cache = self.cache();
                let c = cache.get(name)?;
                if !self.alive(c, now) || c.checked.elapsed() >= self.ttl + self.grace {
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
        let req = self.request(reqwest::Method::POST, name, "/touch");
        tokio::spawn(async move {
            if let Err(e) = req.send().await {
                tracing::debug!(error = %wayhouse_http::error_chain(&e), "session touch failed");
            }
        });
    }

    /// Ends the session now. The cache entry goes first, so this replica refuses the cookie even
    /// if the controller cannot be reached; the others catch up within [`CACHE_TTL`] once it can.
    pub async fn revoke(&self, id: &str) {
        let name = name_of(id);
        self.cache().remove(&name);
        match self
            .request(reqwest::Method::DELETE, &name, "")
            .send()
            .await
        {
            Ok(r) if r.status().is_success() || r.status() == reqwest::StatusCode::NOT_FOUND => {}
            Ok(r) => tracing::warn!(status = r.status().as_u16(), "session revoke refused"),
            Err(e) => {
                tracing::warn!(error = %wayhouse_http::error_chain(&e), "session revoke not delivered")
            }
        }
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
        touches: u32,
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
        ) -> StatusCode {
            let mut g = lock(&m);
            if g.down {
                return StatusCode::SERVICE_UNAVAILABLE;
            }
            g.caps.push(q.get("cap").cloned().unwrap_or_default());
            if g.full {
                return StatusCode::CONFLICT;
            }
            g.records.insert(n, v);
            StatusCode::NO_CONTENT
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
            let mut g = lock(&m);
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
        let app = Router::new()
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
        let sso = store.start_sso(admin(), DAY).await.unwrap();
        assert_eq!(store.lookup(&local).await.unwrap().role, Role::Viewer);
        assert_eq!(store.lookup(&sso).await.unwrap().role, Role::Admin);
        assert_eq!(lock(&m).records.len(), 1, "only the SSO session is shared");
        store.revoke_any(&sso).await;
        store.revoke_any(&local).await;
        assert!(store.lookup(&sso).await.is_none() && store.lookup(&local).await.is_none());
        assert!(!store.is_live_any(&sso).await);
    }
}
