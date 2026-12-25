//! `--controller <url>` config source (`docs/10` "The controller"; phase
//! 10+11 slice 3 in `docs/08-roadmap.md`). Replaces the file `--config` +
//! `reload::run` pair: [`fetch_current`] gets the first revision at startup
//! (used the same way `wayhouse_config::load` is for file mode), then [`run`]
//! holds a long-lived `GET /config/subscribe?since=<cursor>` connection,
//! feeding every accepted revision through the **same**
//! `reload::apply_config` a file reload uses.
//!
//! A dropped connection reconnects with capped exponential backoff from the
//! last cursor — this is the proxy side of `docs/10` principle 4
//! ("freeze on last-known-good, never clear"): the last-applied snapshot
//! keeps running the whole time, nothing here ever clears it.
//!
//! This is a **single `standalone` controller** client — no hierarchy, no
//! failover between controllers (`docs/10` "Fleet topology" is phase 12).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use wayhouse_core::metrics_defs as m;
use wayhouse_core::sniff::Sniffers;
use wayhouse_core::{Resolvers, RuntimeHandle};

use crate::reload::Applied;
use crate::secrets::Live;
use crate::sniffer_loader::SnifferLoader;

const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// `X-Config-Revision` — set by `wayhouse-controller`'s `GET /config`
/// (`crates/wayhouse-controller/src/api.rs`).
/// The controller revision this process last applied (`0`: none, a file-config proxy). The
/// push to the aggregator reports it so the fleet view can show how far a rollout got.
static APPLIED_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn note_applied(revision: u64) {
    APPLIED_REVISION.store(revision, std::sync::atomic::Ordering::Relaxed);
}

/// The revision in force, if this proxy takes its config from a controller.
pub fn applied_revision() -> Option<u64> {
    Some(APPLIED_REVISION.load(std::sync::atomic::Ordering::Relaxed)).filter(|r| *r > 0)
}

const REVISION_HEADER: &str = "x-config-revision";

/// One-shot `GET /config` — the initial revision + config text, fetched
/// before anything else exists to build a `Snapshot` from (mirrors
/// `wayhouse_config::load` in file mode).
pub async fn fetch_current(base_url: &str, token: Option<&str>) -> anyhow::Result<(u64, String)> {
    let mut req = wayhouse_http::client().get(format!(
        "{base_url}/config?max_schema={}",
        wayhouse_config::version::CONFIG_SCHEMA_VERSION
    ));
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("fetching initial config from {base_url}"))?;
    if !resp.status().is_success() {
        anyhow::bail!(
            "controller {base_url} returned {} for GET /config (has any config ever been submitted to it?)",
            resp.status()
        );
    }
    let revision: u64 = resp
        .headers()
        .get(REVISION_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| {
            anyhow::anyhow!("controller {base_url} response missing {REVISION_HEADER}")
        })?;
    let text = resp.text().await.map_err(|e| {
        anyhow::anyhow!(
            "reading initial config body from {base_url}: {}",
            wayhouse_http::error_chain(&e)
        )
    })?;
    Ok((revision, text))
}

/// Runs forever, reconnecting with backoff on disconnect. `tokio::spawn`ed
/// like `reload::run`; never returns under normal operation.
#[allow(clippy::too_many_arguments)] // mirrors reload::apply_config's shape; a struct doesn't earn its keep for one call site
pub async fn run(
    base_url: String,
    token: wayhouse_http::rotating::Token,
    since: u64,
    handle: RuntimeHandle,
    resolvers: Arc<Resolvers>,
    sniffer_loader: Option<Arc<SnifferLoader>>,
    sniffers: Arc<Sniffers>,
    live: Arc<Live>,
) {
    // Owned by this loop and passed by `&mut` into `subscribe_once` so a
    // revision applied just before a mid-stream disconnect is still
    // reflected in the reconnect's `?since=` — `subscribe_once` returning
    // `Err` must not roll the cursor back to where the connection started.
    let mut cursor = since;
    let mut backoff = RECONNECT_MIN;
    loop {
        match subscribe_once(
            &base_url,
            wayhouse_http::rotating::signing_of(&token).as_deref(),
            &mut cursor,
            &handle,
            &resolvers,
            sniffer_loader.as_deref(),
            &sniffers,
            &live,
        )
        .await
        {
            Ok(()) => {
                backoff = RECONNECT_MIN;
                tracing::warn!(
                    controller = %base_url,
                    cursor,
                    "controller subscribe stream ended; reconnecting"
                );
            }
            Err(e) => {
                tracing::warn!(
                    error = %format_args!("{e:#}"), controller = %base_url, cursor,
                    "controller subscribe connection failed; keeping the last known \
                     configuration and retrying"
                );
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

/// Holds one subscribe connection until it drops, advancing `*cursor` as
/// revisions are applied. `*cursor` reflects every revision seen even when
/// this returns `Err` partway through a batch — the caller must reconnect
/// from wherever the connection actually got to, never from where it
/// started (see the comment in `run`).
/// `{base_url}/config/subscribe` from `since`, telling the controller the newest config
/// schema this build parses so it never sends a revision that needs more (#202).
fn subscribe_url(base_url: &str, since: u64) -> String {
    format!(
        "{base_url}/config/subscribe?since={since}&max_schema={}",
        wayhouse_config::version::CONFIG_SCHEMA_VERSION
    )
}

#[allow(clippy::too_many_arguments)] // same flat wiring as `run`
async fn subscribe_once(
    base_url: &str,
    token: Option<&str>,
    cursor: &mut u64,
    handle: &RuntimeHandle,
    resolvers: &Resolvers,
    sniffer_loader: Option<&SnifferLoader>,
    sniffers: &Sniffers,
    live: &Live,
) -> anyhow::Result<()> {
    let since = *cursor;
    let url = subscribe_url(base_url, since);
    let mut req = wayhouse_http::client().get(&url);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let mut resp = req
        .send()
        .await
        .with_context(|| format!("connecting to {url}"))?;
    if !resp.status().is_success() {
        anyhow::bail!("controller {url} returned {}", resp.status());
    }
    tracing::info!(controller = %base_url, since, "subscribed to controller config updates");

    let mut buf = wayhouse_http::sse::EventBuffer::new();
    // A revision whose secrets could not be read is not counted as seen: if nothing newer
    // arrives, the stream is dropped after `SECRETS_RETRY` and the reconnect asks for it again.
    let mut retry_at: Option<tokio::time::Instant> = None;

    loop {
        let wait = stream_wait(retry_at, tokio::time::Instant::now());
        let chunk = tokio::time::timeout(wait, resp.chunk())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "subscribe stream from {base_url} sent nothing for {wait:?}{}; reconnecting",
                    if retry_at.is_some() {
                        " after a revision whose secrets could not be read, to retry it"
                    } else {
                        ""
                    }
                )
            })?
            .map_err(|e| {
                anyhow::anyhow!(
                    "reading subscribe stream from {base_url}: {}",
                    wayhouse_http::error_chain(&e)
                )
            })?;
        let Some(bytes) = chunk else {
            return Ok(()); // server closed the stream
        };
        buf.push(&bytes)
            .map_err(|e| anyhow::anyhow!("subscribe stream from {base_url}: {e}"))?;

        // SSE frames one event per blank-line-terminated block; a
        // keep-alive is a comment block with no `data:` line and is simply
        // ignored by `apply_sse_event`.
        while let Some(event) = buf.next_event() {
            if let Some((revision, retry)) =
                apply_sse_event(&event, handle, resolvers, sniffer_loader, sniffers, live).await
            {
                // One deadline from the first failure: a keep-alive must not push it back.
                if retry {
                    retry_at.get_or_insert_with(|| tokio::time::Instant::now() + SECRETS_RETRY);
                } else {
                    retry_at = None;
                    *cursor = revision;
                }
            }
        }
    }
}

/// How long the stream may stay quiet: the idle timeout, or what is left until the retry of a
/// revision whose secrets could not be read.
fn stream_wait(retry_at: Option<tokio::time::Instant>, now: tokio::time::Instant) -> Duration {
    retry_at.map_or(wayhouse_http::sse::IDLE_TIMEOUT, |at| {
        at.saturating_duration_since(now)
    })
}

struct SseRevision {
    revision: u64,
    config: String,
}

/// Parses one SSE event block (`wayhouse-controller`'s `Event::default().data(...)`
/// shape: `data: {"revision":N,"config":"..."}`). `None` for anything that
/// isn't a data event — a keep-alive comment block, or a malformed one —
/// which the caller just ignores rather than treating as a protocol error:
/// the connection is still healthy, there's simply nothing to apply.
fn parse_sse_event(event: &str) -> Option<SseRevision> {
    let data_line = event
        .split('\n')
        .find_map(|line| line.strip_prefix("data:"))?
        .trim_start();

    let payload: serde_json::Value = serde_json::from_str(data_line).ok()?;
    Some(SseRevision {
        revision: payload.get("revision")?.as_u64()?,
        config: payload.get("config")?.as_str()?.to_string(),
    })
}

/// Applies one parsed revision through the same pipeline a file reload uses,
/// and returns the revision number so the caller can advance its cursor —
/// **even when the config was rejected**: an invalid revision must not be
/// replayed forever on every reconnect, the same way a bad file reload
/// doesn't retry itself, it just waits for the next trigger. Returns `None`
/// for anything that wasn't a data event at all (see [`parse_sse_event`]).
/// How long a revision whose secrets could not be read waits for a newer one before the stream
/// is reconnected to fetch it again.
const SECRETS_RETRY: Duration = Duration::from_secs(15);

/// Debounce window, mirrors `reload::DEBOUNCE` — coalesces a burst of
/// `request_reload()` calls (e.g. several intent ops landing close together)
/// into one re-fetch instead of one per call.
const ADMIN_REBUILD_DEBOUNCE: Duration = Duration::from_millis(200);

/// Retry delays for a failed re-fetch after `request_reload()`: the change that asked for
/// the rebuild (a plugin-route overlay, a backend edit) is already recorded locally and
/// nothing asks again, so giving up would leave it unapplied until the next unrelated one.
const REFETCH_RETRY_MIN: Duration = Duration::from_secs(1);
const REFETCH_RETRY_MAX: Duration = Duration::from_secs(30);

/// Calls `fetch` until it succeeds, doubling the wait between attempts up to
/// [`REFETCH_RETRY_MAX`]. Runs on the watcher task only, so a long outage just keeps one
/// task asleep; a newer `request_reload()` during the wait is covered by the next fetch,
/// which always reads the controller's current config.
async fn fetch_with_retry<F, Fut>(mut fetch: F) -> (u64, String)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<(u64, String)>>,
{
    let mut delay = REFETCH_RETRY_MIN;
    loop {
        match fetch().await {
            Ok(got) => return got,
            Err(e) => {
                tracing::warn!(
                    error = %format_args!("{e:#}"), retry_in = ?delay,
                    "could not re-fetch controller config after an admin-triggered reload; retrying"
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(REFETCH_RETRY_MAX);
            }
        }
    }
}

/// The current config, however long it takes to get it.
async fn refetch(base_url: &str, token: &wayhouse_http::rotating::Token) -> (u64, String) {
    // The token is taken on each try: it can change while the controller is away.
    fetch_with_retry(|| async {
        let signing = wayhouse_http::rotating::signing_of(token);
        fetch_current(base_url, signing.as_deref()).await
    })
    .await
}

/// Watches [`RuntimeHandle::reload_requested`] and re-fetches + re-applies
/// the controller's current config on every notification. **Fixes a real
/// gap, not a hypothetical one**: `reload::run` is what normally listens on
/// this `Notify` and rebuilds the snapshot (`crate::admin`'s backend
/// add/patch/delete handlers, and now `crate::intent_client`'s
/// `BackendAdd`/`BackendRemove`, both call `request_reload()` after mutating
/// `BackendOverlay`) — but `reload::run` is only spawned in file-config mode.
/// In `--controller` mode nothing was watching this `Notify` at all, so a
/// backend added/removed via the admin API (or an intent op) silently never
/// took effect: `request_reload()` fired into the void. Found via this
/// slice's live end-to-end smoke test (a `backend_add` intent op logged as
/// "applied" but never showed up in `GET /pools`), not by inspection — the
/// same class of gap `docs/10`'s "phase-5 admin verbs become 'controller
/// writes a revision'" is explicitly meant to close, just surfacing one hop
/// earlier than the intent log itself.
///
/// `tokio::spawn`ed by `main.rs` alongside [`run`] whenever `--controller`
/// is set. Re-fetching the whole config rather than caching the last-applied
/// `Config` locally keeps this in sync with the controller by construction
/// (no second copy of "what's current" to drift) at the cost of one cheap
/// `GET /config` per debounced burst — control-plane, human/operator-paced,
/// not a hot path.
pub async fn watch_admin_reloads(
    base_url: String,
    token: wayhouse_http::rotating::Token,
    handle: RuntimeHandle,
    resolvers: Arc<Resolvers>,
    sniffer_loader: Option<Arc<SnifferLoader>>,
    sniffers: Arc<Sniffers>,
    live: Arc<Live>,
) {
    let admin = handle.reload_requested().clone();
    loop {
        admin.notified().await;
        tokio::time::sleep(ADMIN_REBUILD_DEBOUNCE).await;
        // Swallow anything that landed during the debounce window, same
        // coalescing `reload::run` does for its own triggers.
        let _ = tokio::time::timeout(Duration::ZERO, admin.notified()).await;

        let (revision, text) = refetch(&base_url, &token).await;
        apply_refetched(
            revision,
            text,
            &handle,
            &resolvers,
            sniffer_loader.as_deref(),
            &sniffers,
            &live,
        )
        .await;
    }
}

/// Applies the config [`watch_admin_reloads`] fetched.
async fn apply_refetched(
    revision: u64,
    text: String,
    handle: &RuntimeHandle,
    resolvers: &Resolvers,
    sniffer_loader: Option<&SnifferLoader>,
    sniffers: &Sniffers,
    live: &Live,
) {
    if let Err(e) = apply_revision(
        revision,
        text,
        handle,
        resolvers,
        sniffer_loader,
        sniffers,
        live,
        "admin-triggered overlay change",
    )
    .await
    {
        tracing::error!(
            error = %e,
            "re-fetched controller config failed to parse after an admin-triggered reload"
        );
    }
}

/// Applies `text`, revision `revision`. If a newer revision was applied while this one was on
/// its way, that one is applied again instead: the overlays it is merged with may be new.
#[allow(clippy::too_many_arguments)] // same flat wiring as `run`
async fn apply_revision(
    revision: u64,
    text: String,
    handle: &RuntimeHandle,
    resolvers: &Resolvers,
    sniffer_loader: Option<&SnifferLoader>,
    sniffers: &Sniffers,
    live: &Live,
    source_desc: &str,
) -> Result<Applied, wayhouse_config::ConfigError> {
    let mut last = live.last_revision.lock().await;
    let newer = last.clone().filter(|(newest, _)| *newest > revision);
    let (revision, text) = newer.unwrap_or((revision, text));
    let cfg = wayhouse_config::parse_str(&crate::plugin_overlay::merge(&text))?;
    let applied = crate::reload::apply_config(
        cfg,
        handle,
        resolvers,
        sniffer_loader,
        sniffers,
        live,
        source_desc,
    )
    .await;
    if applied == Applied::Yes {
        note_applied(revision);
        *last = Some((revision, text));
    }
    Ok(applied)
}

async fn apply_sse_event(
    event: &str,
    handle: &RuntimeHandle,
    resolvers: &Resolvers,
    sniffer_loader: Option<&SnifferLoader>,
    sniffers: &Sniffers,
    live: &Live,
) -> Option<(u64, bool)> {
    let SseRevision { revision, config } = parse_sse_event(event)?;

    let applied = apply_revision(
        revision,
        config,
        handle,
        resolvers,
        sniffer_loader,
        sniffers,
        live,
        &format!("controller revision {revision}"),
    )
    .await;
    match applied {
        Ok(Applied::Yes | Applied::Rejected) => {}
        Ok(Applied::SecretsUnavailable) => return Some((revision, true)),
        Err(e) => {
            metrics::counter!(m::CONFIG_RELOAD, "result" => "failed").increment(1);
            tracing::error!(
                revision, error = %e,
                "controller pushed an invalid config revision; keeping current configuration"
            );
        }
    }
    Some((revision, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_token_that_changes_between_tries_is_picked_up() {
        use wayhouse_http::rotating::RotatingSecret;
        let live = Arc::new(RotatingSecret::new("old-token"));
        let rotate = live.clone();
        // The controller only knows the new token, which arrives after the first refusal.
        let app = axum::Router::new().route(
            "/config",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let rotate = rotate.clone();
                async move {
                    if headers["authorization"] == "Bearer new-token" {
                        return Ok(([("x-config-revision", "7")], "the-config"));
                    }
                    rotate.rotate("new-token", Duration::ZERO, Duration::ZERO);
                    Err(axum::http::StatusCode::UNAUTHORIZED)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let token = Some(live);
        let got = tokio::time::timeout(Duration::from_secs(20), refetch(&url, &token)).await;
        assert_eq!(got.unwrap(), (7, "the-config".to_string()));
    }

    #[test]
    fn the_retry_deadline_counts_down_whatever_arrives_meanwhile() {
        let t0 = tokio::time::Instant::now();
        assert_eq!(stream_wait(None, t0), wayhouse_http::sse::IDLE_TIMEOUT);
        let at = t0 + SECRETS_RETRY;
        assert_eq!(stream_wait(Some(at), t0), SECRETS_RETRY);
        // Ten seconds on, after a keep-alive: five seconds are left, not a fresh fifteen.
        assert_eq!(
            stream_wait(Some(at), t0 + Duration::from_secs(10)),
            Duration::from_secs(5)
        );
        assert_eq!(
            stream_wait(Some(at), at + Duration::from_secs(1)),
            Duration::ZERO
        );
    }

    #[test]
    fn subscribe_url_announces_the_supported_config_schema() {
        let url = subscribe_url("http://c:1", 7);
        assert_eq!(
            url,
            format!(
                "http://c:1/config/subscribe?since=7&max_schema={}",
                wayhouse_config::version::CONFIG_SCHEMA_VERSION
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_refetch_is_retried_with_a_growing_delay_until_it_succeeds() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let got = fetch_with_retry(|| async {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3 {
                Err(anyhow::anyhow!("controller unreachable"))
            } else {
                Ok((9, "pools: []".to_string()))
            }
        })
        .await;
        assert_eq!(got.0, 9);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        // 1 s + 2 s + 4 s between the four attempts.
        assert_eq!(started.elapsed(), Duration::from_secs(7));
    }

    #[tokio::test(start_paused = true)]
    async fn the_retry_delay_stops_growing_at_the_cap() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        fetch_with_retry(|| async {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 8 {
                Err(anyhow::anyhow!("down"))
            } else {
                Ok((1, String::new()))
            }
        })
        .await;
        // 1+2+4+8+16+30+30+30 (capped at REFETCH_RETRY_MAX).
        assert_eq!(started.elapsed(), Duration::from_secs(121));
    }

    #[test]
    fn parses_a_well_formed_data_event() {
        let event = r#"data: {"revision":7,"config":"pools: []"}"#;
        let parsed = parse_sse_event(event).unwrap();
        assert_eq!(parsed.revision, 7);
        assert_eq!(parsed.config, "pools: []");
    }

    #[test]
    fn a_keep_alive_comment_block_is_not_a_data_event() {
        // axum's `Sse::keep_alive` sends a bare comment line, no `data:`.
        assert!(parse_sse_event(": keep-alive").is_none());
    }

    #[test]
    fn malformed_json_is_ignored_not_a_panic() {
        assert!(parse_sse_event("data: not json").is_none());
    }

    #[test]
    fn a_data_event_missing_a_required_field_is_ignored() {
        assert!(parse_sse_event(r#"data: {"revision":1}"#).is_none());
        assert!(parse_sse_event(r#"data: {"config":"x"}"#).is_none());
    }

    fn event(revision: u64, yaml: &str) -> String {
        format!(
            "data: {}",
            serde_json::json!({ "revision": revision, "config": yaml })
        )
    }

    /// A revision whose secret cannot be read is not counted as seen (the caller must not move the
    /// cursor, so a reconnect asks for it again); a plain refusal of the config is.
    #[tokio::test]
    async fn a_revision_with_unreadable_secrets_is_flagged_for_retry_and_a_refused_one_is_not() {
        let cfg = wayhouse_config::parse_str(
            "pools:\n  - name: p\n    targets: [\"127.0.0.1:9\"]\n    health_check:\n      type: none\nlisteners:\n  - name: l\n    bind: \"127.0.0.1:0\"\n    pool: p\n",
        )
        .unwrap();
        let runtime = wayhouse_core::Runtime::start(
            wayhouse_core::Snapshot::from_config(&cfg),
            Arc::default(),
            1,
        );
        let handle = runtime.handle();
        let apply = |yaml: String| {
            let handle = handle.clone();
            async move {
                apply_sse_event(
                    &event(7, &yaml),
                    &handle,
                    &Resolvers::default(),
                    None,
                    &Sniffers::default(),
                    &Live::default(),
                )
                .await
            }
        };
        let sealed = "schema_version: 4\nsettings:\n  admin:\n    auth_token: { secret: admin-token }\npools:\n  - name: p\n    targets: [\"127.0.0.1:9\"]\n    health_check:\n      type: none\nlisteners:\n  - name: l\n    bind: \"127.0.0.1:0\"\n    pool: p\n";
        assert_eq!(apply(sealed.to_owned()).await, Some((7, true)));
        assert_eq!(apply("pools: [".to_owned()).await, Some((7, false)));
        runtime
            .shutdown_with_grace(Duration::from_millis(100))
            .await;
    }

    /// The re-fetch for an overlay change and the pushed revisions run side by side, so a fetch
    /// that was slow to apply can end up behind a newer push.
    #[tokio::test]
    async fn a_slow_refetch_does_not_put_an_older_revision_back() {
        let yaml = |target: &str| {
            format!(
                "pools:\n  - {{ name: p, targets: [\"{target}\"], health_check: {{ type: none }} }}\nlisteners:\n  - {{ name: l, bind: \"127.0.0.1:0\", pool: p }}\n"
            )
        };
        let runtime = wayhouse_core::Runtime::start(
            wayhouse_core::Snapshot::from_config(
                &wayhouse_config::parse_str(&yaml("127.0.0.1:1")).unwrap(),
            ),
            Arc::default(),
            1,
        );
        let handle = runtime.handle();
        let (resolvers, sniffers, live) =
            (Resolvers::default(), Sniffers::default(), Live::default());
        let targets = || {
            handle.current().pools["p"]
                .backends()
                .iter()
                .map(|b| b.addr.port())
                .collect::<Vec<_>>()
        };
        let ev = event(6, &yaml("127.0.0.1:6"));
        apply_sse_event(&ev, &handle, &resolvers, None, &sniffers, &live).await;
        assert_eq!(targets(), [6]);

        // Fetched before revision 6 was pushed, for an overlay change that must still land.
        handle
            .backend_overlay()
            .add("p", "127.0.0.1:9".parse().unwrap());
        let old = yaml("127.0.0.1:5");
        apply_refetched(5, old, &handle, &resolvers, None, &sniffers, &live).await;
        assert_eq!(targets(), [6, 9]);
        runtime
            .shutdown_with_grace(Duration::from_millis(100))
            .await;
    }
}
