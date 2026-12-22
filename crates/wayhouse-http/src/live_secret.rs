//! A token that follows its source: the file behind `--<name>-file` (or the systemd
//! credential), or the `vault://` reference given there, is read again every refresh interval, and a new value takes over through
//! [`RotatingSecret`], so nothing has to restart. An environment variable is read once.
//!
//! The old value is still sent for [`WINDOW`] intervals and accepted for twice that, so the
//! parties that share a token may pick the change up at different times. To revoke a leaked
//! token at once, restart. A source that cannot be read, or holds a value that would be
//! refused at start, leaves the last good value in place.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::rotating::RotatingSecret;
use crate::secret_arg::{self, Source};
use crate::vault::{Vault, VaultRef};

/// One login for every reference of the process: a `SecretID` or login per token would leave as
/// many tokens on the server.
type SharedVault = Arc<tokio::sync::Mutex<Vault>>;

async fn shared_vault() -> Result<SharedVault, String> {
    static VAULT: tokio::sync::OnceCell<SharedVault> = tokio::sync::OnceCell::const_new();
    let vault = VAULT
        .get_or_try_init(|| async {
            Vault::from_env().map(|v| Arc::new(tokio::sync::Mutex::new(v)))
        })
        .await?;
    Ok(vault.clone())
}

/// How often a file is read again, unless `WAYHOUSE_SECRET_REFRESH_SEC` says otherwise.
const INTERVAL: Duration = Duration::from_secs(60);

/// How many intervals the old value is still sent after a change.
pub const WINDOW: u32 = 5;

/// A check may compare with another watched token, so checking and switching happen under one
/// lock: two tokens that must differ cannot both move to the same value.
static SWITCH: Mutex<()> = Mutex::new(());

/// Counts reads that left the last value in place. Label `name`.
pub const REFRESH_FAILURES: &str = "wayhouse_secret_refresh_failures_total";

/// The secret `name` from the same sources as [`secret_arg::resolve`], refused by `check` at
/// start as later, and followed while the process runs. `None` when no source provides one.
/// Needs a tokio runtime.
pub async fn watch(
    name: &'static str,
    file: Option<&Path>,
    check: impl Fn(&str) -> Result<(), String> + Send + 'static,
) -> Result<Option<Arc<RotatingSecret>>, String> {
    let Some(source) = secret_arg::locate(name, file) else {
        return Ok(None);
    };
    let interval = std::env::var("WAYHOUSE_SECRET_REFRESH_SEC")
        .ok()
        .map(|v| match v.parse() {
            Ok(n) if n > 0 => Ok(Duration::from_secs(n)),
            _ => Err("WAYHOUSE_SECRET_REFRESH_SEC must be a number of seconds above 0".to_string()),
        })
        .transpose()?
        .unwrap_or(INTERVAL);
    // The admin API of a proxy takes the old token for 600 s, which a slower poll could outlast.
    if interval > INTERVAL {
        return Err("WAYHOUSE_SECRET_REFRESH_SEC must be at most 60".to_string());
    }
    let vault = match source {
        Source::Vault(_) => Some(shared_vault().await?),
        _ => None,
    };
    start(name, source, vault, interval, check).await.map(Some)
}

async fn start(
    name: &'static str,
    source: Source,
    vault: Option<SharedVault>,
    interval: Duration,
    check: impl Fn(&str) -> Result<(), String> + Send + 'static,
) -> Result<Arc<RotatingSecret>, String> {
    let value = read(name, &source, vault.as_ref()).await?;
    check(&value)?;
    // A pipe or device can be read once; reading it again would block a worker for good.
    let follow = match &source {
        Source::File(path) => path.is_file(),
        Source::Vault(_) => true,
        Source::Env(..) => false,
    };
    let mut watcher = Watcher::new(name, source, vault, &value, interval, check);
    let secret = watcher.secret.clone();
    if follow {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                watcher.poll().await;
            }
        });
    }
    Ok(secret)
}

/// The value of `source` now; `vault` is `Some` for a Vault source.
async fn read(name: &str, source: &Source, vault: Option<&SharedVault>) -> Result<String, String> {
    match (source, vault) {
        (Source::Vault(reference), Some(vault)) => {
            vault
                .lock()
                .await
                .read(name, &VaultRef::parse(reference)?)
                .await
        }
        _ => source.read(name),
    }
}

struct Watcher<C> {
    name: &'static str,
    source: Source,
    vault: Option<SharedVault>,
    check: C,
    secret: Arc<RotatingSecret>,
    interval: Duration,
    /// A new value seen once. It takes over when the next read agrees, so a file caught
    /// half-written never becomes the token.
    pending: Option<String>,
    failing: bool,
}

impl<C: Fn(&str) -> Result<(), String>> Watcher<C> {
    fn new(
        name: &'static str,
        source: Source,
        vault: Option<SharedVault>,
        value: &str,
        interval: Duration,
        check: C,
    ) -> Self {
        Self {
            name,
            source,
            vault,
            check,
            secret: Arc::new(RotatingSecret::new(value)),
            interval,
            pending: None,
            failing: false,
        }
    }

    async fn poll(&mut self) {
        if matches!(&self.source, Source::File(path) if !path.is_file()) {
            return self.fail("not a regular file");
        }
        let value = match read(self.name, &self.source, self.vault.as_ref()).await {
            Ok(v) => v,
            Err(e) => return self.fail(&e),
        };
        if self.secret.is_current(&value) {
            self.pending = None;
            self.failing = false;
            return;
        }
        let switch = SWITCH.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(e) = (self.check)(&value) {
            drop(switch);
            return self.fail(&e);
        }
        self.failing = false;
        if self.pending.as_deref() != Some(value.as_str()) {
            self.pending = Some(value);
            return;
        }
        self.pending = None;
        let window = self.interval * WINDOW;
        self.secret.rotate(&value, window, window * 2);
        tracing::info!(
            secret = self.name,
            "secret changed; the new value is in use"
        );
    }

    /// Logged when it starts failing, counted every time.
    fn fail(&mut self, why: &str) {
        self.pending = None;
        metrics::counter!(REFRESH_FAILURES, "name" => self.name).increment(1);
        if !self.failing {
            self.failing = true;
            tracing::warn!(secret = self.name, error = why, "keeping the last value");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "old-token-0123456789";
    const NEW: &str = "new-token-0123456789";

    fn watcher(path: &Path) -> Watcher<impl Fn(&str) -> Result<(), String>> {
        std::fs::write(path, OLD).unwrap();
        Watcher::new(
            "auth-token",
            Source::File(path.to_owned()),
            None,
            OLD,
            Duration::from_secs(60),
            |v| crate::policy::check_secret("--auth-token", v),
        )
    }

    #[tokio::test]
    async fn a_new_value_takes_over_once_two_reads_agree_and_the_old_one_is_still_accepted() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        let mut w = watcher(&f);
        std::fs::write(&f, format!("{NEW}\n")).unwrap();
        w.poll().await;
        // One read may have caught a half-written file.
        assert!(!w.secret.accepts(NEW));
        w.poll().await;
        assert!(w.secret.accepts(NEW));
        assert!(w.secret.accepts(OLD));
        assert_eq!(&*w.secret.signing(), OLD);
    }

    #[tokio::test]
    async fn a_value_that_changes_between_the_two_reads_is_not_taken() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        let mut w = watcher(&f);
        std::fs::write(&f, &NEW[..17]).unwrap();
        w.poll().await;
        std::fs::write(&f, NEW).unwrap();
        w.poll().await;
        assert!(!w.secret.accepts(&NEW[..17]));
        assert!(!w.secret.accepts(NEW));
        w.poll().await;
        assert!(w.secret.accepts(NEW));
    }

    #[tokio::test]
    async fn an_empty_short_or_missing_source_keeps_the_last_value() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        let mut w = watcher(&f);
        for bad in ["", "short"] {
            std::fs::write(&f, bad).unwrap();
            w.poll().await;
            w.poll().await;
            assert_eq!(w.secret.accepted().len(), 1, "{bad:?}");
            assert!(w.secret.accepts(OLD));
        }
        std::fs::remove_file(&f).unwrap();
        w.poll().await;
        w.poll().await;
        assert!(w.secret.accepts(OLD));
    }

    #[tokio::test]
    async fn watching_a_file_picks_up_a_change_on_its_own() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        std::fs::write(&f, OLD).unwrap();
        let live = start(
            "auth-token",
            Source::File(f.clone()),
            None,
            Duration::from_millis(5),
            |_| Ok(()),
        )
        .await
        .unwrap();
        std::fs::write(&f, NEW).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !live.accepts(NEW) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_pipe_is_read_once_and_never_again() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("p");
        let made = std::process::Command::new("mkfifo")
            .arg(&f)
            .status()
            .unwrap();
        assert!(made.success());
        let writer = f.clone();
        std::thread::spawn(move || std::fs::write(writer, OLD).unwrap());
        let live = start(
            "auth-token",
            Source::File(f),
            None,
            Duration::from_millis(5),
            |_| Ok(()),
        )
        .await
        .unwrap();
        // A second read would block this single-threaded runtime for good.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(live.accepts(OLD));
    }

    /// Two tokens that must differ, both changed to the same value at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_watchers_cannot_both_take_a_value_the_other_refuses() {
        let d = tempfile::tempdir().unwrap();
        for round in 0..500 {
            let files = [d.path().join("a"), d.path().join("b")];
            std::fs::write(&files[0], OLD).unwrap();
            std::fs::write(&files[1], "other-token-0123456789").unwrap();
            let secrets: [_; 2] = std::array::from_fn(|i| {
                Arc::new(RotatingSecret::new(
                    &std::fs::read_to_string(&files[i]).unwrap(),
                ))
            });
            let barrier = std::sync::Barrier::new(2);
            let handle = tokio::runtime::Handle::current();
            std::thread::scope(|scope| {
                for i in 0..2 {
                    let (files, secrets, barrier) = (&files, &secrets, &barrier);
                    let handle = handle.clone();
                    scope.spawn(move || {
                        let other = secrets[1 - i].clone();
                        let mut w = Watcher::new(
                            "t",
                            Source::File(files[i].clone()),
                            None,
                            &secrets[i].signing(),
                            Duration::from_secs(60),
                            move |v| {
                                if other.accepts(v) {
                                    return Err("same".into());
                                }
                                std::thread::yield_now();
                                Ok(())
                            },
                        );
                        w.secret = secrets[i].clone();
                        w.pending = Some(NEW.to_owned());
                        std::fs::write(&files[i], NEW).unwrap();
                        barrier.wait();
                        handle.block_on(w.poll());
                    });
                }
            });
            assert!(
                !(secrets[0].is_current(NEW) && secrets[1].is_current(NEW)),
                "round {round}"
            );
        }
    }

    #[tokio::test]
    async fn watching_a_vault_reference_picks_up_a_new_version() {
        let value = Arc::new(std::sync::Mutex::new(OLD));
        let served = value.clone();
        let app = axum::Router::new().route(
            "/v1/kv/data/a",
            axum::routing::get(move || async move {
                let v = *served.lock().unwrap();
                format!(r#"{{"data":{{"data":{{"token":"{v}"}}}}}}"#)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let vault = Vault::new(
            move |k| match k {
                "WAYHOUSE_VAULT_ADDR" => Some(addr.clone()),
                "WAYHOUSE_VAULT_TOKEN" => Some("the-token".into()),
                _ => None,
            },
            None,
        )
        .unwrap();
        let live = start(
            "auth-token",
            Source::Vault("vault://kv/a#token".into()),
            Some(Arc::new(tokio::sync::Mutex::new(vault))),
            Duration::from_millis(5),
            |_| Ok(()),
        )
        .await
        .unwrap();
        assert!(live.accepts(OLD));
        *value.lock().unwrap() = NEW;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !live.accepts(NEW) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_weak_value_at_start_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        std::fs::write(&f, "short").unwrap();
        let e = start(
            "auth-token",
            Source::File(f),
            None,
            Duration::from_secs(60),
            |v| crate::policy::check_secret("--auth-token", v),
        )
        .await
        .err()
        .unwrap();
        assert!(e.contains("too short") && !e.contains("\"short\""), "{e}");
    }
}
