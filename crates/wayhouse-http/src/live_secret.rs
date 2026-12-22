//! A token that follows its source: the file behind `--<name>-file` (or the systemd
//! credential) is read again every refresh interval, and a new value takes over through
//! [`RotatingSecret`], so nothing has to restart. An environment variable is read once.
//!
//! The old value is still sent for [`WINDOW`] intervals and accepted for twice that, so the
//! parties that share a token may pick the change up at different times. To revoke a leaked
//! token at once, restart. A source that cannot be read, or holds a value that would be
//! refused at start, leaves the last good value in place.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::rotating::RotatingSecret;
use crate::secret_arg::{self, Source};

/// How often a file is read again, unless `WAYHOUSE_SECRET_REFRESH_SEC` says otherwise.
const INTERVAL: Duration = Duration::from_secs(60);

/// How many intervals the old value is still sent after a change.
pub const WINDOW: u32 = 5;

/// Counts reads that left the last value in place. Label `name`.
pub const REFRESH_FAILURES: &str = "wayhouse_secret_refresh_failures_total";

/// The secret `name` from the same sources as [`secret_arg::resolve`], refused by `check` at
/// start as later, and followed while the process runs. `None` when no source provides one.
/// Needs a tokio runtime.
pub fn watch(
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
    start(name, source, interval, check).map(Some)
}

fn start(
    name: &'static str,
    source: Source,
    interval: Duration,
    check: impl Fn(&str) -> Result<(), String> + Send + 'static,
) -> Result<Arc<RotatingSecret>, String> {
    let value = source.read(name)?;
    check(&value)?;
    let follow = matches!(source, Source::File(_));
    let mut watcher = Watcher::new(name, source, &value, interval, check);
    let secret = watcher.secret.clone();
    if follow {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                watcher.poll();
            }
        });
    }
    Ok(secret)
}

struct Watcher<C> {
    name: &'static str,
    source: Source,
    check: C,
    secret: Arc<RotatingSecret>,
    interval: Duration,
    /// A new value seen once. It takes over when the next read agrees, so a file caught
    /// half-written never becomes the token.
    pending: Option<String>,
    failing: bool,
}

impl<C: Fn(&str) -> Result<(), String>> Watcher<C> {
    fn new(name: &'static str, source: Source, value: &str, interval: Duration, check: C) -> Self {
        Self {
            name,
            source,
            check,
            secret: Arc::new(RotatingSecret::new(value)),
            interval,
            pending: None,
            failing: false,
        }
    }

    fn poll(&mut self) {
        let value = match self.source.read(self.name) {
            Ok(v) => v,
            Err(e) => return self.fail(&e),
        };
        if self.secret.is_current(&value) {
            self.pending = None;
            self.failing = false;
            return;
        }
        if let Err(e) = (self.check)(&value) {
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
            OLD,
            Duration::from_secs(60),
            |v| crate::policy::check_secret("--auth-token", v),
        )
    }

    #[test]
    fn a_new_value_takes_over_once_two_reads_agree_and_the_old_one_is_still_accepted() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        let mut w = watcher(&f);
        std::fs::write(&f, format!("{NEW}\n")).unwrap();
        w.poll();
        // One read may have caught a half-written file.
        assert!(!w.secret.accepts(NEW));
        w.poll();
        assert!(w.secret.accepts(NEW));
        assert!(w.secret.accepts(OLD));
        assert_eq!(&*w.secret.signing(), OLD);
    }

    #[test]
    fn a_value_that_changes_between_the_two_reads_is_not_taken() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        let mut w = watcher(&f);
        std::fs::write(&f, &NEW[..17]).unwrap();
        w.poll();
        std::fs::write(&f, NEW).unwrap();
        w.poll();
        assert!(!w.secret.accepts(&NEW[..17]));
        assert!(!w.secret.accepts(NEW));
        w.poll();
        assert!(w.secret.accepts(NEW));
    }

    #[test]
    fn an_empty_short_or_missing_source_keeps_the_last_value() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        let mut w = watcher(&f);
        for bad in ["", "short"] {
            std::fs::write(&f, bad).unwrap();
            w.poll();
            w.poll();
            assert_eq!(w.secret.accepted().len(), 1, "{bad:?}");
            assert!(w.secret.accepts(OLD));
        }
        std::fs::remove_file(&f).unwrap();
        w.poll();
        w.poll();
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
            Duration::from_millis(5),
            |_| Ok(()),
        )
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

    #[test]
    fn a_weak_value_at_start_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        std::fs::write(&f, "short").unwrap();
        let e = start(
            "auth-token",
            Source::File(f),
            Duration::from_secs(60),
            |v| crate::policy::check_secret("--auth-token", v),
        )
        .err()
        .unwrap();
        assert!(e.contains("too short") && !e.contains("\"short\""), "{e}");
    }
}
