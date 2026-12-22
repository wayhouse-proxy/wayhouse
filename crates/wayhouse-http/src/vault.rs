//! `vault://<mount>/<path>#<field>`: one field of a KV version 2 secret in Vault or OpenBao.
//!
//! The server is `WAYHOUSE_VAULT_ADDR` (https, or http on loopback), with the optional
//! `WAYHOUSE_VAULT_NAMESPACE` and `WAYHOUSE_VAULT_CA_FILE`. The login credential is the one
//! secret that cannot come from Vault: a token (`vault-token`) or an AppRole (`vault-role-id`
//! and `vault-secret-id`), each from `WAYHOUSE_<NAME>_FILE`, `$CREDENTIALS_DIRECTORY/<name>`
//! or `WAYHOUSE_<NAME>`. Files are read again on every use, so an agent can renew them.
//!
//! Errors carry the status and never a response body, which may hold secrets.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reqwest::header::HeaderValue;
use reqwest::StatusCode;
use url::Url;

use crate::secret_arg::{self, Source};

pub const PREFIX: &str = "vault://";

const MAX_BODY: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
/// A new AppRole login did not cure a 403: how long until the next try.
const LOGIN_PAUSE: Duration = Duration::from_secs(600);

/// A parsed `vault://` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultRef {
    /// shortcut: the first segment, so a nested mount (`team/kv`) cannot be named yet.
    mount: String,
    path: Vec<String>,
    field: String,
}

impl VaultRef {
    pub fn parse(s: &str) -> Result<Self, String> {
        let bad = || format!("{s:?} is not vault://<mount>/<path>#<field>");
        let (path, field) = s
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.split_once('#'))
            .ok_or_else(bad)?;
        let mut segments = path.split('/').map(str::to_owned);
        let mount = segments.next().ok_or_else(bad)?;
        let path: Vec<String> = segments.collect();
        let plain = |s: &String| !matches!(s.as_str(), "" | "." | "..");
        if field.is_empty() || path.is_empty() || !plain(&mount) || !path.iter().all(plain) {
            return Err(bad());
        }
        Ok(Self {
            mount,
            path,
            field: field.to_owned(),
        })
    }
}

impl std::fmt::Display for VaultRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.path.join("/");
        write!(f, "{PREFIX}{}/{path}#{}", self.mount, self.field)
    }
}

enum Login {
    Token(Source),
    AppRole {
        role_id: Source,
        secret_id: Source,
        /// The login token and when to get a new one.
        session: Option<(String, Instant)>,
        /// No login for a 403 before this.
        paused_until: Option<Instant>,
    },
}

/// A connection to one Vault server.
pub struct Vault {
    base: Url,
    namespace: Option<String>,
    client: reqwest::Client,
    login: Login,
}

impl Vault {
    /// From the process environment, see the module docs.
    pub fn from_env() -> Result<Self, String> {
        let creds = std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from);
        Self::new(|k| std::env::var(k).ok(), creds.as_deref())
    }

    pub(crate) fn new(
        env: impl Fn(&str) -> Option<String>,
        creds: Option<&Path>,
    ) -> Result<Self, String> {
        let addr =
            env("WAYHOUSE_VAULT_ADDR").ok_or("a vault:// reference needs WAYHOUSE_VAULT_ADDR")?;
        if crate::bearer::sends_bearer_in_clear(&addr) {
            return Err("WAYHOUSE_VAULT_ADDR must be an https:// URL".into());
        }
        let base = Url::parse(&addr).map_err(|e| format!("WAYHOUSE_VAULT_ADDR: {e}"))?;
        let locate = |name: &str| {
            let var = format!("WAYHOUSE_{}_FILE", name.to_uppercase().replace('-', "_"));
            let file = env(&var).map(PathBuf::from);
            secret_arg::locate_with(name, file.as_deref(), creds, &env)
        };
        let login = match (
            locate("vault-token"),
            locate("vault-role-id"),
            locate("vault-secret-id"),
        ) {
            (Some(token), _, _) => Login::Token(token),
            (None, Some(role_id), Some(secret_id)) => Login::AppRole {
                role_id,
                secret_id,
                session: None,
                paused_until: None,
            },
            _ => {
                return Err(
                    "a vault:// reference needs a login: vault-token, or vault-role-id \
                            and vault-secret-id"
                        .into(),
                )
            }
        };
        let roots = match env("WAYHOUSE_VAULT_CA_FILE") {
            Some(path) => crate::load_ca_file(Path::new(&path)).map_err(|e| e.to_string())?,
            None => Vec::new(),
        };
        // No redirects: reqwest would take the token header along to wherever they point.
        let mut builder = crate::builder_with(&roots);
        // Plain http only goes to loopback, with the token in the clear: no `HTTP_PROXY` may see it.
        if base.scheme() == "http" {
            builder = builder.no_proxy();
        }
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()
            .map_err(|e| format!("vault client: {}", crate::error_chain(&e)))?;
        Ok(Self {
            base,
            namespace: env("WAYHOUSE_VAULT_NAMESPACE"),
            client,
            login,
        })
    }

    /// The field `secret` names, as it is now.
    pub async fn read(&mut self, name: &str, secret: &VaultRef) -> Result<String, String> {
        let url = self.url(
            ["v1", &secret.mount, "data"]
                .into_iter()
                .chain(secret.path.iter().map(String::as_str)),
        )?;
        let mut retried = false;
        let response = loop {
            let token = self.token(retried).await?;
            let response = self
                .send(self.client.get(url.clone()), Some(&token))
                .await?;
            // An AppRole token may be revoked before its lease ends: log in once more. A
            // policy that forbids the read answers 403 too, and each login leaves a token
            // behind on the server, so a 403 that survives one pauses further logins.
            match &mut self.login {
                Login::AppRole { paused_until, .. }
                    if response.status() == StatusCode::FORBIDDEN =>
                {
                    if retried {
                        *paused_until = Some(Instant::now() + LOGIN_PAUSE);
                    } else if paused_until.is_none_or(|until| Instant::now() >= until) {
                        retried = true;
                        continue;
                    }
                    break response;
                }
                _ => break response,
            }
        };
        let body = json(response, &secret.to_string()).await?;
        let value = body["data"]["data"][&secret.field]
            .as_str()
            .ok_or_else(|| format!("{secret}: no text field of that name"))?;
        // Cleaned like a file: `vault kv put key=@file` stores the line break too.
        secret_arg::clean(name, &secret.to_string(), value.to_owned())
    }

    /// The token to read with; `renew` logs in even though the session has not run out. The
    /// session is only replaced by a login that worked: the other secrets still read with it.
    async fn token(&mut self, renew: bool) -> Result<String, String> {
        let (role_id, secret_id) = match &self.login {
            Login::Token(source) => return source.read("vault-token"),
            Login::AppRole {
                session: Some((token, until)),
                ..
            } if !renew && Instant::now() < *until => return Ok(token.clone()),
            Login::AppRole {
                role_id, secret_id, ..
            } => (
                role_id.read("vault-role-id")?,
                secret_id.read("vault-secret-id")?,
            ),
        };
        match self.log_in(&role_id, &secret_id).await {
            Ok(token) => Ok(token),
            Err(e) => {
                if let Login::AppRole { paused_until, .. } = &mut self.login {
                    *paused_until = renew
                        .then(|| Instant::now() + LOGIN_PAUSE)
                        .or(*paused_until);
                }
                Err(e)
            }
        }
    }

    async fn log_in(&mut self, role_id: &str, secret_id: &str) -> Result<String, String> {
        let url = self.url(["v1", "auth", "approle", "login"])?;
        let body = serde_json::json!({ "role_id": role_id, "secret_id": secret_id }).to_string();
        let response = self.send(self.client.post(url).body(body), None).await?;
        let body = json(response, "the AppRole login").await?;
        let token = body["auth"]["client_token"]
            .as_str()
            .ok_or("the AppRole login returned no token")?
            .to_owned();
        let lease = body["auth"]["lease_duration"].as_u64().unwrap_or(0);
        if let Login::AppRole { session, .. } = &mut self.login {
            let until = Instant::now() + Duration::from_secs(lease / 3 * 2);
            *session = Some((token.clone(), until));
        }
        Ok(token)
    }

    fn url<'a>(&self, segments: impl IntoIterator<Item = &'a str>) -> Result<Url, String> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| "WAYHOUSE_VAULT_ADDR cannot take a path")?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    async fn send(
        &self,
        mut request: reqwest::RequestBuilder,
        token: Option<&str>,
    ) -> Result<reqwest::Response, String> {
        if let Some(token) = token {
            let mut value = HeaderValue::from_str(token)
                .map_err(|_| "the Vault token is not a valid header value")?;
            value.set_sensitive(true);
            request = request.header("x-vault-token", value);
        }
        if let Some(namespace) = &self.namespace {
            request = request.header("x-vault-namespace", namespace);
        }
        request
            .send()
            .await
            .map_err(|e| format!("vault: {}", crate::error_chain(&e)))
    }
}

async fn json(response: reqwest::Response, what: &str) -> Result<serde_json::Value, String> {
    let status = response.status();
    if status != StatusCode::OK {
        return Err(format!("vault answered {status} for {what}"));
    }
    let body = crate::read_capped(response, MAX_BODY)
        .await
        .map_err(|e| format!("vault: {e}"))?;
    // The parser's message can quote the body.
    crate::json::from_body(body).map_err(|_| format!("vault sent no JSON for {what}"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};

    use super::*;

    #[derive(Default)]
    struct Fake {
        logins: AtomicUsize,
        /// The first read with a login token is answered 403, as for a revoked one.
        revoke_once: bool,
        /// Every read is refused, as for a policy that does not allow it.
        forbid: bool,
        /// The `SecretID` works for one login only.
        single_use: bool,
        reads: AtomicUsize,
    }

    async fn login(State(f): State<Arc<Fake>>, body: String) -> impl IntoResponse {
        if body != r#"{"role_id":"the-role","secret_id":"the-secret"}"# {
            return (StatusCode::BAD_REQUEST, String::new());
        }
        let n = f.logins.fetch_add(1, Ordering::SeqCst);
        if f.single_use && n > 0 {
            return (StatusCode::BAD_REQUEST, String::new());
        }
        (
            StatusCode::OK,
            format!(r#"{{"auth":{{"client_token":"login-{n}","lease_duration":3600}}}}"#),
        )
    }

    async fn read(State(f): State<Arc<Fake>>, headers: HeaderMap) -> impl IntoResponse {
        let token = headers["x-vault-token"].to_str().unwrap().to_owned();
        if token != "the-token" && !token.starts_with("login-") {
            return (StatusCode::FORBIDDEN, "leak-me".to_string());
        }
        if f.reads.fetch_add(1, Ordering::SeqCst) == 0 && f.revoke_once || f.forbid {
            return (StatusCode::FORBIDDEN, String::new());
        }
        let ns = headers
            .get("x-vault-namespace")
            .map_or("none", |v| v.to_str().unwrap());
        (
            StatusCode::OK,
            format!(r#"{{"data":{{"data":{{"token":"value-for-{ns}","num":7}}}}}}"#),
        )
    }

    async fn serve(fake: Arc<Fake>) -> String {
        let app = axum::Router::new()
            .route("/v1/auth/approle/login", post(login))
            .route("/v1/kv/data/wayhouse/proxy", get(read))
            .route(
                "/v1/kv/data/closed",
                get(|| async { StatusCode::FORBIDDEN }),
            )
            .route(
                "/v1/kv/data/moved",
                get(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/x")]) }),
            )
            .with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn client(vars: &[(&str, &str)]) -> Result<Vault, String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Vault::new(
            move |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()),
            None,
        )
    }

    fn secret(s: &str) -> VaultRef {
        VaultRef::parse(s).unwrap()
    }

    #[test]
    fn a_reference_is_a_mount_a_path_and_a_field() {
        let r = secret("vault://kv/wayhouse/proxy#token");
        assert_eq!(r.mount, "kv");
        assert_eq!(r.path, ["wayhouse", "proxy"]);
        assert_eq!(r.field, "token");
        for bad in [
            "vault://kv/a",
            "vault://kv/a#",
            "vault://kv#f",
            "vault:///a#f",
            "vault://kv//a#f",
            "vault://kv/../sys#f",
            "vault://kv/./a#f",
            "kv/a#f",
        ] {
            assert!(VaultRef::parse(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_token_login_reads_the_field_with_the_namespace() {
        let addr = serve(Arc::default()).await;
        let mut v = client(&[
            ("WAYHOUSE_VAULT_ADDR", &addr),
            ("WAYHOUSE_VAULT_NAMESPACE", "team"),
            ("WAYHOUSE_VAULT_TOKEN", "the-token"),
        ])
        .unwrap();
        let got = v
            .read("auth-token", &secret("vault://kv/wayhouse/proxy#token"))
            .await;
        assert_eq!(got.unwrap(), "value-for-team");
    }

    #[tokio::test]
    async fn errors_name_the_problem_and_never_quote_the_server() {
        let addr = serve(Arc::default()).await;
        let base = [("WAYHOUSE_VAULT_ADDR", addr.as_str())];
        let mut wrong = client(&[base[0], ("WAYHOUSE_VAULT_TOKEN", "nope")]).unwrap();
        let e = wrong
            .read("auth-token", &secret("vault://kv/wayhouse/proxy#token"))
            .await
            .unwrap_err();
        assert!(
            e.contains("403") && !e.contains("leak-me") && !e.contains("nope"),
            "{e}"
        );

        let mut v = client(&[base[0], ("WAYHOUSE_VAULT_TOKEN", "the-token")]).unwrap();
        for (path, want) in [
            ("vault://kv/absent#token", "404"),
            ("vault://kv/wayhouse/proxy#other", "no text field"),
            ("vault://kv/wayhouse/proxy#num", "no text field"),
            // A redirect would carry the token to wherever it points.
            ("vault://kv/moved#token", "307"),
        ] {
            let e = v.read("auth-token", &secret(path)).await.unwrap_err();
            assert!(e.contains(want), "{path}: {e}");
        }
    }

    #[tokio::test]
    async fn approle_logs_in_once_and_again_after_a_403() {
        let fake = Arc::new(Fake {
            revoke_once: true,
            ..Fake::default()
        });
        let addr = serve(fake.clone()).await;
        let mut v = client(&[
            ("WAYHOUSE_VAULT_ADDR", &addr),
            ("WAYHOUSE_VAULT_ROLE_ID", "the-role"),
            ("WAYHOUSE_VAULT_SECRET_ID", "the-secret"),
        ])
        .unwrap();
        let r = secret("vault://kv/wayhouse/proxy#token");
        assert_eq!(v.read("auth-token", &r).await.unwrap(), "value-for-none");
        assert_eq!(v.read("auth-token", &r).await.unwrap(), "value-for-none");
        assert_eq!(fake.logins.load(Ordering::SeqCst), 2);
    }

    /// One login serves every token, so a new one that fails must not take the old one along.
    #[tokio::test]
    async fn a_403_keeps_the_login_until_a_new_one_succeeds() {
        let fake = Arc::new(Fake {
            single_use: true,
            ..Fake::default()
        });
        let addr = serve(fake.clone()).await;
        let mut v = client(&[
            ("WAYHOUSE_VAULT_ADDR", &addr),
            ("WAYHOUSE_VAULT_ROLE_ID", "the-role"),
            ("WAYHOUSE_VAULT_SECRET_ID", "the-secret"),
        ])
        .unwrap();
        let open = secret("vault://kv/wayhouse/proxy#token");
        let closed = secret("vault://kv/closed#token");
        v.read("auth-token", &open).await.unwrap();
        for _ in 0..5 {
            assert!(v.read("ha-token", &closed).await.is_err());
        }
        v.read("auth-token", &open).await.unwrap();
        // The failed login pauses the next one.
        assert_eq!(fake.logins.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_line_break_at_the_end_of_a_value_is_dropped_as_for_a_file() {
        let app = axum::Router::new().route(
            "/v1/kv/data/a",
            get(|| async { r#"{"data":{"data":{"token":"from-a-file\r\n","nl":"\n"}}}"# }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut v = client(&[
            ("WAYHOUSE_VAULT_ADDR", &addr),
            ("WAYHOUSE_VAULT_TOKEN", "the-token"),
        ])
        .unwrap();
        let got = v.read("auth-token", &secret("vault://kv/a#token")).await;
        assert_eq!(got.unwrap(), "from-a-file");
        assert!(v
            .read("auth-token", &secret("vault://kv/a#nl"))
            .await
            .is_err());
    }

    /// A refused policy looks like a revoked token: one more login, then no more for a while.
    #[tokio::test]
    async fn a_lasting_403_does_not_log_in_again_and_again() {
        let fake = Arc::new(Fake {
            forbid: true,
            ..Fake::default()
        });
        let addr = serve(fake.clone()).await;
        let mut v = client(&[
            ("WAYHOUSE_VAULT_ADDR", &addr),
            ("WAYHOUSE_VAULT_ROLE_ID", "the-role"),
            ("WAYHOUSE_VAULT_SECRET_ID", "the-secret"),
        ])
        .unwrap();
        let r = secret("vault://kv/wayhouse/proxy#token");
        for _ in 0..5 {
            assert!(v.read("auth-token", &r).await.unwrap_err().contains("403"));
        }
        assert_eq!(fake.logins.load(Ordering::SeqCst), 2);
    }

    /// Run by the test below, in a process of its own because the proxy comes from the
    /// environment.
    #[tokio::test]
    #[ignore = "needs HTTP_PROXY"]
    async fn read_with_a_proxy_in_the_environment() {
        let addr = serve(Arc::default()).await;
        let mut v = client(&[
            ("WAYHOUSE_VAULT_ADDR", &addr),
            ("WAYHOUSE_VAULT_TOKEN", "the-token"),
        ])
        .unwrap();
        v.read("auth-token", &secret("vault://kv/wayhouse/proxy#token"))
            .await
            .unwrap();
    }

    #[test]
    fn a_plain_http_address_never_goes_through_a_proxy() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "vault::tests::read_with_a_proxy_in_the_environment",
                "--exact",
                "--ignored",
            ])
            // Nothing listens there, so a request sent to the proxy fails.
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("http_proxy", "http://127.0.0.1:1")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("REQUEST_METHOD")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success() && out.contains("1 passed"), "{out}");
    }

    #[test]
    fn a_missing_or_clear_text_address_and_a_missing_login_are_refused() {
        let token = ("WAYHOUSE_VAULT_TOKEN", "the-token");
        assert!(client(&[token])
            .err()
            .unwrap()
            .contains("WAYHOUSE_VAULT_ADDR"));
        let e = client(&[("WAYHOUSE_VAULT_ADDR", "http://vault.example:8200"), token])
            .err()
            .unwrap();
        assert!(e.contains("https"), "{e}");
        let e = client(&[("WAYHOUSE_VAULT_ADDR", "https://vault.example:8200")])
            .err()
            .unwrap();
        assert!(e.contains("vault-token"), "{e}");
    }
}
