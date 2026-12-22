//! Where a binary gets a token or password from, so it never has to sit on the command line
//! (visible in `ps`, `/proc/<pid>/cmdline` and `docker inspect`).
//!
//! The lookup order for a secret called `name` (for example `auth-token`) is:
//! 1. the file named by `--<name>-file`,
//! 2. `$CREDENTIALS_DIRECTORY/<name>` (what systemd's `LoadCredential=` provides),
//! 3. the environment variable `WAYHOUSE_<NAME>` with `-` as `_` (for example
//!    `WAYHOUSE_AUTH_TOKEN`).
//!
//! A file's trailing newline is dropped; an empty secret is an error, never "no secret", so a
//! mis-mounted file cannot silently turn authentication off.

use std::path::{Path, PathBuf};

/// The secret `name`, or `None` when no source provides one.
pub fn resolve(name: &str, file: Option<&Path>) -> Result<Option<String>, String> {
    locate(name, file).map(|s| s.read(name)).transpose()
}

/// Where a secret comes from.
#[derive(Clone, PartialEq, Eq)]
pub enum Source {
    /// `--<name>-file` or the systemd credential: it can change while the process runs.
    File(PathBuf),
    /// A `vault://` reference given as `--<name>-file`, resolved by [`crate::live_secret`].
    Vault(String),
    /// The environment variable, read once: `(variable, value)`.
    Env(String, String),
}

impl Source {
    /// The value as it is now, cleaned as at start.
    pub fn read(&self, name: &str) -> Result<String, String> {
        match self {
            Self::File(path) => read(name, path),
            Self::Env(var, value) => clean(name, var, value.clone()),
            Self::Vault(_) => Err(format!(
                "--{name}-file: this program cannot read vault:// references yet"
            )),
        }
    }
}

/// The source that provides `name`, or `None` when none does.
#[must_use]
pub fn locate(name: &str, file: Option<&Path>) -> Option<Source> {
    locate_with(name, file, credentials_dir().as_deref(), |k| {
        std::env::var(k).ok()
    })
}

fn credentials_dir() -> Option<PathBuf> {
    std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from)
}

pub(crate) fn locate_with(
    name: &str,
    file: Option<&Path>,
    creds_dir: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<Source> {
    if let Some(path) = file {
        return Some(match path.to_str() {
            Some(r) if r.starts_with(crate::vault::PREFIX) => Source::Vault(r.to_owned()),
            _ => Source::File(path.to_owned()),
        });
    }
    if let Some(dir) = creds_dir {
        let path = dir.join(name);
        if path.is_file() {
            return Some(Source::File(path));
        }
    }
    let var = format!("WAYHOUSE_{}", name.to_uppercase().replace('-', "_"));
    env(&var).map(|v| Source::Env(var, v))
}

#[cfg(test)]
fn resolve_with(
    name: &str,
    file: Option<&Path>,
    creds_dir: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>, String> {
    locate_with(name, file, creds_dir, env)
        .map(|s| s.read(name))
        .transpose()
}

fn read(name: &str, path: &Path) -> Result<String, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("--{name}-file {}: {e}", path.display()))?;
    clean(name, &path.display().to_string(), raw)
}

pub(crate) fn clean(name: &str, source: &str, mut v: String) -> Result<String, String> {
    while v.ends_with('\n') || v.ends_with('\r') {
        v.pop();
    }
    if v.is_empty() {
        return Err(format!("--{name} from {source} is empty"));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn a_vault_reference_is_not_read_as_a_file() {
        let r = Path::new("vault://kv/a#token");
        let e = resolve_with("auth-token", Some(r), None, no_env).unwrap_err();
        assert!(e.contains("vault://") && !e.contains("No such file"), "{e}");
    }

    #[test]
    fn a_file_wins_and_loses_its_trailing_newline() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        std::fs::write(&f, "from-file-0123456789\n").unwrap();
        let got = resolve_with("auth-token", Some(&f), Some(d.path()), |_| {
            Some("env".into())
        });
        assert_eq!(got.unwrap().as_deref(), Some("from-file-0123456789"));
    }

    #[test]
    fn the_credentials_directory_comes_before_the_environment() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("auth-token"), "from-creds-0123456789").unwrap();
        let got = resolve_with("auth-token", None, Some(d.path()), |_| Some("env".into()));
        assert_eq!(got.unwrap().as_deref(), Some("from-creds-0123456789"));
        // A credentials directory without this secret falls through to the environment.
        let other = tempfile::tempdir().unwrap();
        let got = resolve_with("auth-token", None, Some(other.path()), |k| {
            (k == "WAYHOUSE_AUTH_TOKEN").then(|| "from-env-0123456789".into())
        });
        assert_eq!(got.unwrap().as_deref(), Some("from-env-0123456789"));
    }

    #[test]
    fn nothing_set_is_none_but_empty_and_missing_files_are_errors() {
        assert_eq!(resolve_with("auth-token", None, None, no_env), Ok(None));
        let d = tempfile::tempdir().unwrap();
        let empty = d.path().join("e");
        std::fs::write(&empty, "\n").unwrap();
        assert!(resolve_with("auth-token", Some(&empty), None, no_env).is_err());
        assert!(resolve_with("auth-token", Some(&d.path().join("missing")), None, no_env).is_err());
        assert!(resolve_with("auth-token", None, None, |_| Some(String::new())).is_err());
    }
}
