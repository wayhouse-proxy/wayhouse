//! The issuance and renewal loop. Only the Raft leader (or a standalone controller) runs it.
//!
//! Per enabled site that is due, it runs one DNS-01 or HTTP-01 order through the site's solver, seals the
//! new private key under the cluster keyring and commits the certificate as one entry tagged
//! with the leader's term, so a deposed leader's late result is dropped. A failure advances a
//! replicated backoff, so a new leader continues it instead of hammering the CA.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use wayhouse_acme::{
    renew, AccountCreds, AcmeCa, CertBundle, DelegatedSolver, DnsSolver, HttpSolver, IssueError,
    Redacted, SolverError,
};

use super::types::{
    cert_slot, AcmeOp, Applied, Attempt, ChallengeKind, HttpChallenge, Site, StoredAccount,
    StoredCert,
};
use super::types::{ACCOUNT_SLOT, SEAL_SCOPE};
use super::AcmeStore;
use crate::ha::{HaHandle, WriteRequest, WriteResponse};
use crate::plugins::secrets::KeyringHandle;

/// Failed orders allowed per site and hour before the loop waits out the window, so a
/// misconfigured DNS plugin cannot burn the CA's failed-validation limit.
pub const MAX_FAILURES_PER_HOUR: u32 = 5;
const WINDOW_SECS: u64 = 3600;
/// The longest pause a CA's `Retry-After` can impose on a site.
const MAX_RETRY_AFTER_SECS: u64 = 7 * 86_400;

/// Why an order failed, and how long the CA asked to wait (`Retry-After` on a rate limit).
struct Failure {
    why: String,
    pause_secs: Option<u64>,
}

impl From<String> for Failure {
    fn from(why: String) -> Self {
        Self {
            why,
            pause_secs: None,
        }
    }
}

impl From<&str> for Failure {
    fn from(why: &str) -> Self {
        why.to_string().into()
    }
}

impl From<&IssueError> for Failure {
    fn from(e: &IssueError) -> Self {
        let pause_secs = match e {
            IssueError::RateLimited { retry_after } => {
                // A rate limit without a header still waits out a full backoff window.
                retry_after.map(|d| d.as_secs().min(MAX_RETRY_AFTER_SECS))
            }
            _ => None,
        };
        Self {
            why: e.to_string(),
            pause_secs,
        }
    }
}

/// Resolves a site's `dns_plugin` to the solver that drives it. `None` means the plugin is
/// not available on this node (not installed, disabled, not approved for the trigger).
pub trait SolverSource: Send + Sync {
    /// `propagation_timeout` is the site's: how long the provider may take to show a record,
    /// which also bounds one call to the plugin.
    fn solver_for(
        &self,
        dns_plugin: &str,
        propagation_timeout: Duration,
    ) -> Option<Arc<dyn DnsSolver>>;
}

/// The solver source of a controller that has no DNS plugin hook yet: every order fails with a
/// recorded, visible reason.
pub struct NoSolvers;

impl SolverSource for NoSolvers {
    fn solver_for(&self, _: &str, _: Duration) -> Option<Arc<dyn DnsSolver>> {
        None
    }
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    })
}

pub struct Runner {
    store: AcmeStore,
    ca: AcmeCa,
    directory_url: String,
    /// Whether this CA's certificates are untrusted (staging, loopback); see
    /// [`super::untrusted_ca`].
    untrusted_ca: bool,
    solvers: Arc<dyn SolverSource>,
    keyring: KeyringHandle,
    ha: Option<Arc<HaHandle>>,
    clock: Clock,
}

/// Why a site was skipped or how its pass ended, for tests and the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pass {
    /// Not the leader.
    Follower,
    /// Nothing is issued: no usable keyring, or a member that cannot decode ACME entries yet.
    Held,
    /// Ran; the sites that were issued and the ones that failed.
    Ran {
        issued: Vec<String>,
        failed: Vec<String>,
    },
}

impl Runner {
    pub fn new(
        store: AcmeStore,
        ca: AcmeCa,
        directory_url: &str,
        solvers: Arc<dyn SolverSource>,
        keyring: KeyringHandle,
        ha: Option<Arc<HaHandle>>,
        clock: Clock,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            ca,
            directory_url: directory_url.to_string(),
            untrusted_ca: super::untrusted_ca(directory_url),
            solvers,
            keyring,
            ha,
            clock,
        })
    }

    /// Where this node issues. Standalone: `Some(0)`. HA leader: `Some(term)`. Follower: `None`.
    fn lead(&self) -> Option<u64> {
        let Some(ha) = &self.ha else {
            return Some(0);
        };
        let m = ha.raft.metrics().borrow().clone();
        (m.current_leader == Some(ha.node_id)).then_some(m.current_term)
    }

    /// Runs forever: a pass at start, then on every store change and at least every minute.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut changed = self.store.watch();
            loop {
                let _ = self.run_once().await;
                tokio::select! {
                    _ = changed.changed() => {}
                    () = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
            }
        })
    }

    /// One pass over every site.
    pub async fn run_once(&self) -> Pass {
        let Some(term) = self.lead() else {
            return Pass::Follower;
        };
        let ring = self.keyring.current();
        let held = ring.active_id().is_none();
        metrics::gauge!("wayhouse_acme_held").set(if held { 1.0 } else { 0.0 });
        let now = (self.clock)();
        let sites = match self.store.sites() {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "acme: could not read the sites");
                return Pass::Ran {
                    issued: vec![],
                    failed: vec![],
                };
            }
        };
        for site in &sites {
            if let Ok(Some(c)) = self.store.cert(&site.name) {
                #[allow(clippy::cast_precision_loss)]
                metrics::gauge!("wayhouse_acme_cert_expiry_seconds", "site" => site.name.clone())
                    .set(c.not_after as f64 - now as f64);
            }
        }
        if held {
            if !sites.is_empty() {
                tracing::warn!(
                    "acme: holding issuance, this node has no secret key (--secret-key-file)"
                );
            }
            return Pass::Held;
        }
        if let Some(ha) = &self.ha {
            if let Err(why) = super::check_support(ha).await {
                tracing::warn!(%why, "acme: holding issuance");
                return Pass::Held;
            }
        }
        // The `acme_issuance` kill switch: no new orders or renewals; certificates already
        // served keep working until they expire.
        if !crate::features::on(wayhouse_config::features::ACME_ISSUANCE) {
            tracing::warn!("acme: issuance is switched off (feature acme_issuance)");
            return Pass::Held;
        }
        self.prune_challenges(now).await;
        let (mut issued, mut failed) = (vec![], vec![]);
        for site in sites.iter().filter(|s| s.enabled) {
            match self.due(site, now) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(e) => {
                    tracing::error!(site = %site.name, error = %e, "acme: could not read site state");
                    continue;
                }
            }
            let outcome = self.issue_site(site, term, now).await;
            let left = self.ca.take_cleanup_failures();
            match outcome {
                Ok(()) => {
                    if !left.is_empty() {
                        self.record_leftovers(site, &left).await;
                    }
                    metrics::counter!("wayhouse_acme_issue_total", "result" => "ok").increment(1);
                    issued.push(site.name.clone());
                }
                Err(mut why) => {
                    if !left.is_empty() {
                        // Both parts are cut first, so the note is never the part that is lost.
                        why.why = format!(
                            "{}; {}",
                            one_line(&why.why, 280),
                            one_line(&leftovers_note(&left), 200)
                        );
                    }
                    metrics::counter!("wayhouse_acme_issue_total", "result" => "error")
                        .increment(1);
                    tracing::warn!(site = %site.name, error = %why.why, "acme: issuance failed");
                    // The order may have run for a while: the pause starts now.
                    self.record_failure(site, &why, (self.clock)()).await;
                    failed.push(site.name.clone());
                }
            }
        }
        Pass::Ran { issued, failed }
    }

    /// Drops HTTP-01 answers a crashed order left behind.
    async fn prune_challenges(&self, now: u64) {
        let stale = self
            .store
            .challenges()
            .is_ok_and(|all| all.iter().any(|c| c.expires_at <= now));
        if stale {
            if let Err(e) = self.propose(AcmeOp::ChallengesPrune { now }).await {
                tracing::warn!(error = %e, "acme: could not prune expired HTTP-01 answers");
            }
        }
    }

    fn due(&self, site: &Site, now: u64) -> Result<bool, super::AcmeStoreError> {
        if let Some(a) = self.store.attempt(&site.name)? {
            // A pause longer than any we set comes from a clock that was far ahead.
            if a.next_attempt_at > now && a.next_attempt_at <= now + MAX_RETRY_AFTER_SECS {
                return Ok(false);
            }
        }
        Ok(match self.store.cert(&site.name)? {
            None => true,
            Some(c) => {
                // As sets: the order of the names is not a change.
                c.names.iter().collect::<BTreeSet<_>>() != site.names.iter().collect()
                    // Moved from a staging CA to a trusted one: replace the rehearsal cert.
                    || (c.untrusted && !self.untrusted_ca)
                    || renew::due(c.issued_at, c.not_after, now, jitter(&site.name))
            }
        })
    }

    async fn issue_site(&self, site: &Site, term: u64, now: u64) -> Result<(), Failure> {
        let wait = Duration::from_secs(site.propagation_timeout_secs);
        let (bundle, _) = match site.challenge {
            ChallengeKind::Dns01 => {
                let solver = self
                    .solvers
                    .solver_for(&site.dns_plugin, wait)
                    .ok_or_else(|| {
                        format!(
                            "the DNS plugin {:?} is not available on this node",
                            site.dns_plugin
                        )
                    })?;
                // A site whose challenge names are CNAMEd elsewhere writes its records there.
                let solver: Arc<dyn DnsSolver> = match &site.challenge_zone {
                    Some(zone) => Arc::new(DelegatedSolver::new(solver, zone)),
                    None => solver,
                };
                let creds = self.account().await?;
                self.ca
                    .issue_within(Some(&creds), &site.names, solver.as_ref(), now, wait)
                    .await
            }
            ChallengeKind::Http01 => {
                let creds = self.account().await?;
                let publisher = Publisher {
                    runner: self,
                    // Long enough for the order, short enough that a crash leaves no litter.
                    valid_for: wait.as_secs() + self.ca.margin().as_secs(),
                };
                self.ca
                    .issue_http_within(Some(&creds), &site.names, &publisher, now, wait)
                    .await
            }
        }
        .map_err(|e| Failure::from(&e))?;
        let stored = self.seal_cert(site, &bundle)?;
        let op = AcmeOp::CertIssued {
            site: site.name.clone(),
            tagged_term: term,
            cert: stored,
        };
        match self.propose(op).await? {
            Applied::Done => Ok(()),
            Applied::WrongTerm => {
                Err("this node stopped leading during the order; the result was dropped".into())
            }
            Applied::Stale => {
                Err("the site changed during the order; the result was dropped".into())
            }
            other => Err(format!("the certificate was refused: {other:?}").into()),
        }
    }

    /// The stored account's credentials; creates the account on first use and again when
    /// `--acme-ca` moved to another CA (an account belongs to one CA). Two leaders that race
    /// converge on the first stored one, the other's account is orphaned at the CA.
    async fn account(&self) -> Result<AccountCreds, String> {
        let current = self.store.account().map_err(|e| e.to_string())?;
        if current.is_none_or(|a| a.directory_url != self.directory_url) {
            let fresh = self
                .ca
                .ensure_account(None)
                .await
                .map_err(|e| e.to_string())?;
            let sealed = self
                .keyring
                .current()
                .seal(
                    SEAL_SCOPE,
                    ACCOUNT_SLOT,
                    fresh.credentials.expose().as_bytes(),
                )
                .map_err(|e| e.to_string())?;
            let stored = StoredAccount {
                directory_url: self.directory_url.clone(),
                account_url: fresh.account_url,
                sealed,
            };
            self.propose(AcmeOp::AccountSet(stored)).await?;
        }
        let stored = self
            .store
            .account()
            .map_err(|e| e.to_string())?
            .ok_or("the account was not stored")?;
        if stored.directory_url != self.directory_url {
            return Err("the stored account belongs to another CA".into());
        }
        let plain = self
            .keyring
            .current()
            .open(SEAL_SCOPE, ACCOUNT_SLOT, &stored.sealed)
            .map_err(|e| format!("the account key cannot be opened: {e}"))?;
        let credentials =
            std::str::from_utf8(plain.expose()).map_err(|_| "the account key is malformed")?;
        Ok(AccountCreds {
            account_url: stored.account_url,
            credentials: Redacted::new(credentials),
        })
    }

    fn seal_cert(&self, site: &Site, bundle: &CertBundle) -> Result<StoredCert, String> {
        let version = self
            .store
            .cert(&site.name)
            .map_err(|e| e.to_string())?
            .map_or(1, |c| c.version + 1);
        let sealed_key = self
            .keyring
            .current()
            .seal(
                SEAL_SCOPE,
                &cert_slot(&site.name, version),
                bundle.key_pem.expose().as_bytes(),
            )
            .map_err(|e| e.to_string())?;
        Ok(StoredCert {
            version,
            chain_pem: bundle.chain_pem.clone(),
            sealed_key,
            not_after: bundle.not_after,
            issued_at: bundle.issued_at,
            serial: bundle.serial.clone(),
            names: bundle.names.clone(),
            untrusted: self.untrusted_ca,
        })
    }

    /// The order succeeded but the provider kept a challenge record: say so in the site status
    /// (a notice, not a failure: no backoff) until the next issuance clears it.
    async fn record_leftovers(&self, site: &Site, left: &[String]) {
        let attempt = Attempt {
            last_error: Some(one_line(
                &format!("issued, but {}", leftovers_note(left)),
                500,
            )),
            ..Attempt::default()
        };
        if let Err(e) = self
            .propose(AcmeOp::Attempt {
                site: site.name.clone(),
                attempt,
            })
            .await
        {
            tracing::warn!(site = %site.name, error = %e, "acme: could not record the leftover records");
        }
    }

    async fn record_failure(&self, site: &Site, failure: &Failure, now: u64) {
        let prev = self
            .store
            .attempt(&site.name)
            .ok()
            .flatten()
            .unwrap_or_default();
        let window = prev.window_start..prev.window_start + WINDOW_SECS;
        let (window_start, window_failures) = if window.contains(&now) {
            (prev.window_start, prev.window_failures + 1)
        } else {
            (now, 1)
        };
        let mut wait = renew::backoff(prev.failures).as_secs();
        if let Some(pause) = failure.pause_secs {
            wait = wait.max(pause);
        }
        if window_failures >= MAX_FAILURES_PER_HOUR {
            wait = wait.max(window_start + WINDOW_SECS - now);
        }
        let attempt = Attempt {
            failures: prev.failures + 1,
            next_attempt_at: now + wait,
            last_error: Some(one_line(&failure.why, 500)),
            window_start,
            window_failures,
        };
        if let Err(e) = self
            .propose(AcmeOp::Attempt {
                site: site.name.clone(),
                attempt,
            })
            .await
        {
            tracing::warn!(site = %site.name, error = %e, "acme: could not record the failure");
        }
    }

    /// Commits `op`: locally, or under HA as one Raft entry.
    async fn propose(&self, op: AcmeOp) -> Result<Applied, String> {
        let Some(ha) = &self.ha else {
            return self.store.apply_local(&op).map_err(|e| e.to_string());
        };
        match ha.raft.client_write(WriteRequest::Acme(op)).await {
            Ok(done) => match done.data {
                WriteResponse::AcmeResult(a) => Ok(a),
                other => Err(format!("unexpected answer {other:?}")),
            },
            Err(e) => Err(format!("could not commit through raft: {e}")),
        }
    }
}

/// Publishes HTTP-01 answers through the same replicated log as everything else, so every
/// controller node (the one the gateways ask may be a follower) serves them.
struct Publisher<'a> {
    runner: &'a Runner,
    /// How long an answer lives, counted from the moment it is published: the sites of one
    /// pass are issued one after another, so the pass start would already be stale.
    valid_for: u64,
}

#[async_trait::async_trait]
impl HttpSolver for Publisher<'_> {
    async fn present(&self, token: &str, key_authorization: &str) -> Result<(), SolverError> {
        let op = AcmeOp::ChallengeSet(HttpChallenge {
            token: token.to_string(),
            key_authorization: key_authorization.to_string(),
            expires_at: (self.runner.clock)() + self.valid_for,
        });
        match self.runner.propose(op).await {
            Ok(Applied::Done) => Ok(()),
            Ok(other) => Err(SolverError(format!("the answer was refused: {other:?}"))),
            Err(e) => Err(SolverError(e)),
        }
    }

    async fn cleanup(&self, token: &str) -> Result<(), SolverError> {
        let op = AcmeOp::ChallengeDelete {
            token: token.to_string(),
        };
        self.runner
            .propose(op)
            .await
            .map(|_| ())
            .map_err(SolverError)
    }
}

/// A stable value in `[0, 1]` per site, so sites issued together do not renew together.
fn leftovers_note(left: &[String]) -> String {
    format!(
        "the TXT record could not be removed ({}); remove it at the DNS provider",
        left.join("; ")
    )
}

/// An error text for the site status: control characters (a CA or plugin message is not
/// trusted text) and runs of blanks collapse to one space, at most `max` characters.
fn one_line(why: &str, max: usize) -> String {
    let cleaned: String = why
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

fn jitter(site: &str) -> f64 {
    let h = site
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
    f64::from(h % 1000) / 999.0
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use wayhouse_acme::testing::{FailKind, FakeCa, MemDns};

    use super::*;
    use crate::plugins::secrets::Keyring;

    const DAY: u64 = 86_400;
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    /// Serves the plugin named `dns`; `stuck` makes its `cleanup` always fail, `asked_for`
    /// remembers the propagation timeout the runner passed.
    struct OneSolver {
        dns: MemDns,
        stuck: bool,
        asked_for: Arc<AtomicU64>,
    }
    impl OneSolver {
        fn of(dns: MemDns) -> Self {
            Self {
                dns,
                stuck: false,
                asked_for: Arc::default(),
            }
        }
    }
    impl SolverSource for OneSolver {
        fn solver_for(&self, plugin: &str, wait: Duration) -> Option<Arc<dyn DnsSolver>> {
            self.asked_for.store(wait.as_secs(), Ordering::SeqCst);
            (plugin == "dns").then(|| match self.stuck {
                true => Arc::new(StuckCleanup(self.dns.clone())) as Arc<dyn DnsSolver>,
                false => Arc::new(self.dns.clone()),
            })
        }
    }

    struct StuckCleanup(MemDns);
    #[async_trait::async_trait]
    impl DnsSolver for StuckCleanup {
        async fn present(&self, f: &str, v: &str) -> Result<(), SolverError> {
            self.0.present(f, v).await
        }
        async fn cleanup(&self, _: &str, _: &str) -> Result<(), SolverError> {
            Err(SolverError("provider busy".into()))
        }
        async fn wait_visible(&self, f: &str, v: &str, t: Duration) -> Result<(), SolverError> {
            self.0.wait_visible(f, v, t).await
        }
    }

    struct Fixture {
        runner: Arc<Runner>,
        store: AcmeStore,
        fake: FakeCa,
        dns: MemDns,
        now: Arc<AtomicU64>,
        keyring: KeyringHandle,
        asked_for: Arc<AtomicU64>,
        db: crate::kv::Db,
        _dir: tempfile::TempDir,
    }

    async fn fixture_with(keyring: KeyringHandle) -> Fixture {
        fixture_using(keyring, false).await
    }

    async fn fixture_using(keyring: KeyringHandle, stuck: bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::kv::Db::open(dir.path()).unwrap();
        let store = AcmeStore::open(&db).unwrap();
        store.seed_gateway("gw1");
        let dns = MemDns::default();
        let now = Arc::new(AtomicU64::new(1_800_000_000));
        let clock: Clock = {
            let now = now.clone();
            Arc::new(move || now.load(Ordering::SeqCst))
        };
        let fake = FakeCa::start_with(dns.clone(), clock.clone(), 90 * DAY).await;
        let ca = AcmeCa::new(&fake.directory_url(), true)
            .with_http(FakeCa::http_factory())
            .fast_retry();
        let asked_for = Arc::new(AtomicU64::new(0));
        let runner = Runner::new(
            store.clone(),
            ca,
            &fake.directory_url(),
            Arc::new(OneSolver {
                dns: dns.clone(),
                stuck,
                asked_for: asked_for.clone(),
            }),
            keyring.clone(),
            None,
            clock,
        );
        Fixture {
            runner,
            store,
            fake,
            dns,
            now,
            keyring,
            asked_for,
            db,
            _dir: dir,
        }
    }

    async fn fixture() -> Fixture {
        fixture_with(KeyringHandle::new(Keyring::parse(KEY).unwrap())).await
    }

    fn site(name: &str, host: &str) -> Site {
        Site {
            name: name.into(),
            names: vec![host.into()],
            gateways: vec!["gw1".into()],
            challenge: crate::acme::ChallengeKind::Dns01,
            dns_plugin: "dns".into(),
            challenge_zone: None,
            propagation_timeout_secs: 120,
            enabled: true,
        }
    }

    fn put(f: &Fixture, s: Site) {
        assert_eq!(
            f.store.apply_local(&AcmeOp::SiteSet(s)).unwrap(),
            Applied::Done
        );
    }

    fn ran(issued: &[&str], failed: &[&str]) -> Pass {
        Pass::Ran {
            issued: issued.iter().map(ToString::to_string).collect(),
            failed: failed.iter().map(ToString::to_string).collect(),
        }
    }

    fn http_site(name: &str, host: &str) -> Site {
        Site {
            challenge: ChallengeKind::Http01,
            dns_plugin: String::new(),
            ..site(name, host)
        }
    }

    /// Lets the fake CA read the answers from the store, as a gateway forwarding to a
    /// controller would, and records every token it was shown.
    fn serve_from_store(f: &Fixture) -> Arc<std::sync::Mutex<Vec<String>>> {
        let (store, now) = (f.store.clone(), f.now.clone());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        f.fake.serve_http_challenges_from(move |token| {
            let answer = store
                .challenge(token, now.load(Ordering::SeqCst))
                .unwrap()
                .map(|c| c.key_authorization);
            if answer.is_some() {
                log.lock().unwrap().push(token.to_string());
            }
            answer
        });
        seen
    }

    #[tokio::test]
    async fn an_http_01_site_is_issued_from_answers_the_store_serves_and_leaves_none_behind() {
        let f = fixture().await;
        let seen = serve_from_store(&f);
        put(&f, http_site("web", "web.example.com"));
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        assert_eq!(seen.lock().unwrap().len(), 1, "the CA read the answer");
        assert!(f.store.cert("web").unwrap().is_some());
        assert!(f.store.challenges().unwrap().is_empty(), "withdrawn");
        assert!(f.dns.is_empty());
        assert!(f.dns.log.lock().unwrap().is_empty(), "no DNS plugin call");
    }

    #[tokio::test]
    async fn an_answer_lives_from_when_it_is_published_not_from_the_start_of_the_pass() {
        let f = fixture().await;
        let (store, now) = (f.store.clone(), f.now.clone());
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        // The first site's order takes longer than an answer lives; the second site is
        // published after that and must still be served.
        f.fake.serve_http_challenges_from(move |token| {
            let answer = store
                .challenge(token, now.load(Ordering::SeqCst))
                .unwrap()
                .map(|c| c.key_authorization);
            if first.swap(false, Ordering::SeqCst) {
                now.fetch_add(3_600, Ordering::SeqCst);
            }
            answer
        });
        put(&f, http_site("a", "a.example.com"));
        put(&f, http_site("b", "b.example.com"));
        assert_eq!(f.runner.run_once().await, ran(&["a", "b"], &[]));
    }

    #[tokio::test]
    async fn an_http_01_order_the_ca_cannot_validate_fails_visibly_and_withdraws_its_answer() {
        let f = fixture().await;
        // The CA looks somewhere the controller never published to.
        f.fake.serve_http_challenges_from(|_| None);
        put(&f, http_site("web", "web.example.com"));
        assert_eq!(f.runner.run_once().await, ran(&[], &["web"]));
        let attempt = f.store.attempt("web").unwrap().unwrap();
        assert!(attempt.last_error.unwrap().contains("rejected"));
        assert!(f.store.challenges().unwrap().is_empty());
    }

    #[tokio::test]
    async fn expired_answers_left_by_a_crashed_order_are_pruned_on_the_next_pass() {
        let f = fixture().await;
        let now = f.now.load(Ordering::SeqCst);
        for (token, expires_at) in [("old", now - 1), ("live", now + 600)] {
            let op = AcmeOp::ChallengeSet(HttpChallenge {
                token: token.into(),
                key_authorization: format!("{token}.t"),
                expires_at,
            });
            assert_eq!(f.store.apply_local(&op).unwrap(), Applied::Done);
        }
        f.runner.run_once().await;
        let left: Vec<_> = f
            .store
            .challenges()
            .unwrap()
            .into_iter()
            .map(|c| c.token)
            .collect();
        assert_eq!(left, ["live"]);
    }

    #[tokio::test]
    async fn a_site_with_a_challenge_zone_writes_its_records_there() {
        let f = fixture().await;
        f.dns.cname(
            "_acme-challenge.web.example.com",
            "_acme-challenge.web.example.com.acme.other.net",
        );
        let mut s = site("web", "web.example.com");
        s.challenge_zone = Some("acme.other.net".into());
        put(&f, s);
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        let log = f.dns.log.lock().unwrap().clone();
        assert!(
            log.iter()
                .all(|(_, name)| name == "_acme-challenge.web.example.com.acme.other.net"),
            "{log:?}"
        );
        assert!(f.store.cert("web").unwrap().is_some());
    }

    #[tokio::test]
    async fn issues_a_missing_certificate_and_seals_the_key() {
        let f = fixture().await;
        put(&f, site("web", "panel.example.com"));
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        let c = f.store.cert("web").unwrap().unwrap();
        assert_eq!(c.version, 1);
        assert!(c.chain_pem.contains("BEGIN CERTIFICATE"));
        let key = f
            .keyring
            .current()
            .open("acme", "cert:web@1", &c.sealed_key)
            .unwrap();
        let pem = std::str::from_utf8(key.expose()).unwrap();
        assert!(pem.contains("PRIVATE KEY"));
        // The plaintext key is in no tree of the database, in any form.
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        for name in f.db.tree_names() {
            let tree = f.db.open_tree(&name).unwrap();
            for kv in tree.iter() {
                let (k, v) = kv.unwrap();
                let text = String::from_utf8_lossy(&[k.as_ref(), v.as_ref()].concat()).into_owned();
                assert!(!text.contains(&body[..40]), "key material found in a tree");
            }
        }
        assert!(f.dns.is_empty());
        let account = f.store.account().unwrap().unwrap();
        assert!(!account.account_url.is_empty());
    }

    /// Fails if any file under `dir` (database file, Raft log, snapshots) holds one of the
    /// byte strings; the scan must read something.
    fn assert_absent_on_disk(dir: &std::path::Path, needles: &[(&str, &[u8])]) {
        let mut dirs = vec![dir.to_path_buf()];
        let mut scanned = 0;
        while let Some(d) = dirs.pop() {
            for entry in std::fs::read_dir(d).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let bytes = std::fs::read(&path).unwrap();
                scanned += bytes.len();
                for (what, needle) in needles {
                    assert!(
                        !bytes.windows(needle.len()).any(|w| w == *needle),
                        "{what} is on disk in the clear ({})",
                        path.display()
                    );
                }
            }
        }
        assert!(scanned > 0, "the scan read the files");
    }

    #[tokio::test]
    async fn no_key_material_reaches_the_raw_database_files() {
        use base64::Engine;
        let f = fixture().await;
        put(&f, site("web", "panel.example.com"));
        f.runner.run_once().await;
        let c = f.store.cert("web").unwrap().unwrap();
        let pem = f
            .keyring
            .current()
            .open("acme", "cert:web@1", &c.sealed_key)
            .unwrap();
        let pem = std::str::from_utf8(pem.expose()).unwrap().to_string();
        let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .unwrap();
        let account = f
            .keyring
            .current()
            .open(
                "acme",
                "account",
                &f.store.account().unwrap().unwrap().sealed,
            )
            .unwrap();
        let account = account.expose().to_vec();
        f.db.flush().unwrap();
        assert_absent_on_disk(
            f._dir.path(),
            &[
                ("the key body", b64.as_bytes()),
                ("the key DER", &der[..32]),
                ("a PEM key header", b"PRIVATE KEY"),
                ("the account credentials", &account[..40]),
            ],
        );
    }

    #[tokio::test]
    async fn a_certificate_from_a_staging_or_local_ca_is_marked_untrusted() {
        let f = fixture().await;
        put(&f, site("web", "panel.example.com"));
        f.runner.run_once().await;
        // The fake CA is a loopback directory, which counts as untrusted like the staging CA.
        assert!(f.store.cert("web").unwrap().unwrap().untrusted);
    }

    #[tokio::test]
    async fn a_rate_limit_pauses_for_the_retry_after_the_ca_sent() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        f.fake.retry_after(7200);
        f.fake.fail_next(FailKind::RateLimited);
        let start = f.now.load(Ordering::SeqCst);
        assert_eq!(f.runner.run_once().await, ran(&[], &["web"]));
        let a = f.store.attempt("web").unwrap().unwrap();
        assert_eq!(
            a.next_attempt_at,
            start + 7200,
            "waits what the CA asked, not 5 minutes"
        );
        f.now.store(start + 3600, Ordering::SeqCst);
        assert_eq!(f.runner.run_once().await, ran(&[], &[]), "still paused");
    }

    #[tokio::test]
    async fn a_huge_retry_after_is_capped_at_a_week() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        f.fake.retry_after(90 * DAY);
        f.fake.fail_next(FailKind::RateLimited);
        let start = f.now.load(Ordering::SeqCst);
        f.runner.run_once().await;
        let a = f.store.attempt("web").unwrap().unwrap();
        assert_eq!(a.next_attempt_at, start + 7 * DAY);
    }

    #[tokio::test]
    async fn one_account_serves_every_site() {
        let f = fixture().await;
        put(&f, site("a", "a.example.com"));
        put(&f, site("b", "b.example.com"));
        assert_eq!(f.runner.run_once().await, ran(&["a", "b"], &[]));
        assert_eq!(f.fake.accounts(), 1);
    }

    #[tokio::test]
    async fn renews_at_a_third_of_the_lifetime_left_not_before() {
        let f = fixture().await;
        put(&f, site("web", "panel.example.com"));
        f.runner.run_once().await;
        f.now.fetch_add(45 * DAY, Ordering::SeqCst);
        assert_eq!(
            f.runner.run_once().await,
            ran(&[], &[]),
            "half the life left"
        );
        f.now.fetch_add(20 * DAY, Ordering::SeqCst); // 25 days left of 90
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        assert_eq!(f.store.cert("web").unwrap().unwrap().version, 2);
        assert_eq!(f.fake.issued(), 2);
    }

    #[tokio::test]
    async fn a_changed_name_list_is_reissued_at_once() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        f.runner.run_once().await;
        put(&f, site("web", "b.example.com"));
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        assert_eq!(
            f.store.cert("web").unwrap().unwrap().names,
            vec!["b.example.com"]
        );
    }

    #[tokio::test]
    async fn a_failure_backs_off_and_the_next_pass_waits_then_succeeds() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        f.fake.fail_next(FailKind::Dns);
        assert_eq!(f.runner.run_once().await, ran(&[], &["web"]));
        let a = f.store.attempt("web").unwrap().unwrap();
        assert_eq!(a.failures, 1);
        assert_eq!(a.next_attempt_at, f.now.load(Ordering::SeqCst) + 300);
        assert!(a.last_error.is_some());
        assert!(f.dns.is_empty(), "cleaned up after the failure");
        assert_eq!(
            f.runner.run_once().await,
            ran(&[], &[]),
            "inside the backoff"
        );
        f.now.fetch_add(301, Ordering::SeqCst);
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        assert!(
            f.store.attempt("web").unwrap().is_none(),
            "success clears the state"
        );
    }

    #[tokio::test]
    async fn the_solver_is_built_for_the_sites_propagation_timeout() {
        let f = fixture().await;
        let mut s = site("web", "a.example.com");
        s.propagation_timeout_secs = 777;
        put(&f, s);
        f.runner.run_once().await;
        assert_eq!(f.asked_for.load(Ordering::SeqCst), 777);
    }

    #[tokio::test]
    async fn last_error_is_one_clean_line() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        f.dns.fail_next_present("line one\n\x1b[31mred\u{7}  end");
        f.runner.run_once().await;
        let err = f.store.attempt("web").unwrap().unwrap().last_error.unwrap();
        assert!(!err.chars().any(char::is_control), "{err:?}");
        assert!(err.contains("line one [31mred end"), "{err:?}");
    }

    #[tokio::test]
    async fn a_long_error_does_not_push_the_leftover_note_out_of_last_error() {
        let f = fixture_using(KeyringHandle::new(Keyring::parse(KEY).unwrap()), true).await;
        put(&f, site("web", "a.example.com"));
        f.dns.fail_next_present(&"x".repeat(900));
        f.runner.run_once().await;
        let err = f.store.attempt("web").unwrap().unwrap().last_error.unwrap();
        assert!(err.len() <= 500, "{}", err.len());
        assert!(err.contains("could not be removed"), "{err}");
        assert!(
            err.contains("xxxxxxxx"),
            "the order's own error is kept too: {err}"
        );
    }

    #[tokio::test]
    async fn a_record_that_could_not_be_removed_shows_in_the_site_status() {
        let f = fixture_using(KeyringHandle::new(Keyring::parse(KEY).unwrap()), true).await;
        put(&f, site("web", "a.example.com"));
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        assert!(
            f.store.cert("web").unwrap().is_some(),
            "the order still succeeded"
        );
        let a = f.store.attempt("web").unwrap().unwrap();
        let err = a.last_error.unwrap();
        assert!(err.contains("could not be removed"), "{err}");
        assert!(err.contains("_acme-challenge.a.example.com"), "{err}");
        assert_eq!(a.next_attempt_at, 0, "this is a notice, not a backoff");
        assert_eq!(f.runner.run_once().await, ran(&[], &[]), "no reissue");
    }

    #[tokio::test]
    async fn the_hourly_failure_cap_waits_out_the_window() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        let start = f.now.load(Ordering::SeqCst);
        for _ in 0..MAX_FAILURES_PER_HOUR {
            f.fake.fail_next(FailKind::RateLimited);
            assert_eq!(f.runner.run_once().await, ran(&[], &["web"]));
            let a = f.store.attempt("web").unwrap().unwrap();
            f.now.store(a.next_attempt_at, Ordering::SeqCst);
        }
        let a = f.store.attempt("web").unwrap().unwrap();
        assert_eq!(a.failures, MAX_FAILURES_PER_HOUR);
        assert!(
            a.next_attempt_at >= start + WINDOW_SECS,
            "waits out the hour"
        );
    }

    #[tokio::test]
    async fn without_a_keyring_issuance_is_held() {
        let f = fixture_with(KeyringHandle::default()).await;
        put(&f, site("web", "a.example.com"));
        assert_eq!(f.runner.run_once().await, Pass::Held);
        assert!(f.store.cert("web").unwrap().is_none());
        assert_eq!(f.fake.accounts(), 0, "no account is created either");
    }

    #[tokio::test]
    async fn an_unavailable_dns_plugin_is_a_recorded_failure() {
        let f = fixture().await;
        let mut s = site("web", "a.example.com");
        s.dns_plugin = "missing".into();
        put(&f, s);
        assert_eq!(f.runner.run_once().await, ran(&[], &["web"]));
        let err = f.store.attempt("web").unwrap().unwrap().last_error.unwrap();
        assert!(err.contains("not available"), "{err}");
    }

    #[tokio::test]
    async fn the_acme_issuance_switch_holds_every_order_until_it_is_back_on() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        {
            let _off = wayhouse_config::features::off_here(&["acme_issuance"]);
            assert_eq!(f.runner.run_once().await, Pass::Held);
            assert!(
                f.store.cert("web").unwrap().is_none(),
                "nothing was ordered"
            );
        }
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
    }

    #[tokio::test]
    async fn disabled_sites_are_left_alone() {
        let f = fixture().await;
        let mut s = site("web", "a.example.com");
        s.enabled = false;
        put(&f, s);
        assert_eq!(f.runner.run_once().await, ran(&[], &[]));
    }

    #[tokio::test]
    async fn a_restart_with_an_expired_certificate_renews_immediately() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        f.runner.run_once().await;
        f.now.fetch_add(100 * DAY, Ordering::SeqCst); // long expired, controller was down
        let ca = AcmeCa::new(&f.fake.directory_url(), true)
            .with_http(FakeCa::http_factory())
            .fast_retry();
        let now = f.now.clone();
        let again = Runner::new(
            f.store.clone(),
            ca,
            &f.fake.directory_url(),
            Arc::new(OneSolver::of(f.dns.clone())),
            f.keyring.clone(),
            None,
            Arc::new(move || now.load(Ordering::SeqCst)),
        );
        assert_eq!(again.run_once().await, ran(&["web"], &[]));
        assert_eq!(f.store.cert("web").unwrap().unwrap().version, 2);
    }

    #[tokio::test]
    async fn a_ca_change_gets_a_new_account_and_reissues() {
        let f = fixture().await;
        put(&f, site("web", "a.example.com"));
        f.runner.run_once().await;
        let clock: Clock = {
            let now = f.now.clone();
            Arc::new(move || now.load(Ordering::SeqCst))
        };
        let other = FakeCa::start_with(f.dns.clone(), clock, 90 * DAY).await;
        let ca = AcmeCa::new(&other.directory_url(), true)
            .with_http(FakeCa::http_factory())
            .fast_retry();
        let now = f.now.clone();
        let moved = Runner::new(
            f.store.clone(),
            ca,
            &other.directory_url(),
            Arc::new(OneSolver::of(f.dns.clone())),
            f.keyring.clone(),
            None,
            Arc::new(move || now.load(Ordering::SeqCst)),
        );
        f.now.fetch_add(80 * DAY, Ordering::SeqCst);
        assert_eq!(moved.run_once().await, ran(&["web"], &[]));
        assert_eq!(
            f.store.account().unwrap().unwrap().directory_url,
            other.directory_url()
        );
        assert_eq!(other.accounts(), 1);
        assert_eq!(f.store.cert("web").unwrap().unwrap().version, 2);
    }

    #[tokio::test]
    async fn an_untrusted_certificate_is_reissued_once_the_ca_is_trusted() {
        let mut f = fixture().await;
        put(&f, site("web", "a.example.com"));
        f.runner.run_once().await;
        assert!(f.store.cert("web").unwrap().unwrap().untrusted);
        assert_eq!(
            f.runner.run_once().await,
            ran(&[], &[]),
            "not due while staging"
        );
        // The operator moves from the staging CA to a trusted one: same directory here, but
        // the CA no longer counts as untrusted.
        Arc::get_mut(&mut f.runner).unwrap().untrusted_ca = false;
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        let c = f.store.cert("web").unwrap().unwrap();
        assert_eq!(c.version, 2);
        assert!(!c.untrusted);
        assert_eq!(
            f.runner.run_once().await,
            ran(&[], &[]),
            "trusted is not due again"
        );
    }

    #[tokio::test]
    async fn under_ha_the_leader_issues_through_raft_and_tags_the_term() {
        let (ha, _cluster, _plugins, store, _dir) =
            crate::ha::test_support::single_node_full(1, "127.0.0.1:1").await;
        let dns = MemDns::default();
        let clock = system_clock();
        let fake = FakeCa::start_with(dns.clone(), clock.clone(), 90 * DAY).await;
        let ca = AcmeCa::new(&fake.directory_url(), true)
            .with_http(FakeCa::http_factory())
            .fast_retry();
        let runner = Runner::new(
            store.clone(),
            ca,
            &fake.directory_url(),
            Arc::new(OneSolver::of(dns)),
            KeyringHandle::new(Keyring::parse(KEY).unwrap()),
            Some(ha.clone()),
            clock,
        );
        ha.raft
            .client_write(WriteRequest::Acme(AcmeOp::GatewaySet(
                crate::acme::Gateway {
                    name: "gw1".into(),
                    token_hash: "seed".into(),
                    created_at: 1,
                },
            )))
            .await
            .unwrap();
        let applied = ha
            .raft
            .client_write(WriteRequest::Acme(AcmeOp::SiteSet(site(
                "web",
                "a.example.com",
            ))))
            .await
            .unwrap();
        assert_eq!(applied.data, WriteResponse::AcmeResult(Applied::Done));
        assert_eq!(runner.run_once().await, ran(&["web"], &[]));
        assert_eq!(store.cert("web").unwrap().unwrap().version, 1);
        assert!(store.account().unwrap().is_some());
        // Neither the Raft log nor the state machine's files hold the plaintext key.
        let c = store.cert("web").unwrap().unwrap();
        let key = KeyringHandle::new(Keyring::parse(KEY).unwrap())
            .current()
            .open("acme", "cert:web@1", &c.sealed_key)
            .unwrap();
        let pem = std::str::from_utf8(key.expose()).unwrap();
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        assert_absent_on_disk(
            _dir.path(),
            &[
                ("the key body", body.as_bytes()),
                ("a PEM key header", b"PRIVATE KEY"),
            ],
        );
        // A late result from a deposed leader (another term) is dropped by the state machine.
        let stale = ha
            .raft
            .client_write(WriteRequest::Acme(AcmeOp::CertIssued {
                site: "web".into(),
                tagged_term: 999,
                cert: store
                    .cert("web")
                    .unwrap()
                    .map(|mut c| {
                        c.version = 2;
                        c
                    })
                    .unwrap(),
            }))
            .await
            .unwrap();
        assert_eq!(stale.data, WriteResponse::AcmeResult(Applied::WrongTerm));
    }

    #[tokio::test]
    async fn a_pause_counts_from_the_failure_not_from_the_start_of_the_pass() {
        let f = fixture().await;
        put(&f, http_site("web", "web.example.com"));
        let now = f.now.clone();
        // The order runs for half an hour before the CA gets no usable answer.
        f.fake.serve_http_challenges_from(move |_| {
            now.fetch_max(1_800_001_800, Ordering::SeqCst);
            None
        });
        assert_eq!(f.runner.run_once().await, ran(&[], &["web"]));
        let next = f.store.attempt("web").unwrap().unwrap().next_attempt_at;
        assert!(next > f.now.load(Ordering::SeqCst), "{next}");
    }

    #[tokio::test]
    async fn a_clock_that_was_once_far_ahead_does_not_block_issuance() {
        let f = fixture().await;
        put(&f, site("web", "web.example.com"));
        let real = f.now.load(Ordering::SeqCst);
        let ahead = real + 100 * DAY;
        let attempt = Attempt {
            failures: 1,
            next_attempt_at: ahead + 300,
            last_error: None,
            window_start: ahead,
            window_failures: MAX_FAILURES_PER_HOUR,
        };
        let op = AcmeOp::Attempt {
            site: "web".into(),
            attempt,
        };
        f.store.apply_local(&op).unwrap();
        // The first try fails: the pause after it is an ordinary one again.
        f.runner
            .record_failure(&site("web", "web.example.com"), &"x".into(), real)
            .await;
        let a = f.store.attempt("web").unwrap().unwrap();
        assert!(a.next_attempt_at <= real + WINDOW_SECS, "{a:?}");
        f.store.apply_local(&op).unwrap();
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
    }

    #[tokio::test]
    async fn the_same_names_in_another_order_are_not_reissued() {
        let f = fixture().await;
        let mut s = site("web", "a.example.com");
        s.names.push("b.example.com".into());
        put(&f, s.clone());
        assert_eq!(f.runner.run_once().await, ran(&["web"], &[]));
        s.names.reverse();
        put(&f, s);
        assert_eq!(f.runner.run_once().await, ran(&[], &[]));
    }
}
