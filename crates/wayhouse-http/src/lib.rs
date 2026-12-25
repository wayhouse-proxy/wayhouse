//! The one place the fleet binaries build outbound HTTP clients — and, with the
//! `server` feature, serve HTTPS themselves (the `tls` module, native TLS).
//!
//! `reqwest`'s `rustls-tls` trusts only the Mozilla roots compiled into the
//! binary. `--ca-file` adds an operator's own CAs (a private or internal CA, a
//! self-signed controller) **on top of** those roots — never instead of them.
//!
//! Deliberate simplification: the extra roots are a process-global, set once
//! from `main` via [`init_ca_file`] before any client is built, rather than
//! threaded through every call site. Not set means exactly the old behaviour.
//! [`builder`] / [`client`] still build a fresh client per call, so call sites
//! keep their existing connection and timeout semantics.

// The commit-SHA choice made by `build.rs`; compiled here only so its tests run.
#[cfg(test)]
#[path = "../build_sha.rs"]
mod build_sha;

/// Short git SHA this workspace was built from (`build.rs`), or `"unknown"` when
/// `.git` was unavailable (a source tarball).
pub const COMMIT: &str = env!("WAYHOUSE_GIT_SHA");

/// Largest sniffer module (`.wasm`) any hop accepts: the proxy's `POST /admin/sniffers`, and the
/// aggregator and UI routes in front of it. One constant so the three limits cannot drift.
pub const MAX_SNIFFER_MODULE_BYTES: usize = 8 * 1024 * 1024;

/// `<version> (<commit>)`: what every binary prints for `--version`, so the commit
/// is compiled into each of them (`deploy/check-image-commit.sh` looks for it).
pub const LONG_VERSION: &str = env!("WAYHOUSE_LONG_VERSION");

pub mod bearer;
#[cfg(feature = "server")]
pub mod conn;
pub mod json;
pub mod labels;
pub mod live_secret;
#[cfg(feature = "server")]
pub mod metrics;
pub mod peers;
#[cfg(feature = "server")]
pub mod policy;
pub mod protocol;
pub mod public_ip;
pub mod rotating;
pub mod secret_arg;
pub mod sse;
#[cfg(feature = "server")]
pub mod tls;
pub mod vault;

#[cfg(feature = "server")]
pub mod server;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use reqwest::{Certificate, Client, ClientBuilder};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::CertificateDer;

static EXTRA_ROOTS: OnceLock<Vec<Certificate>> = OnceLock::new();
/// The same `--ca-file` roots as DER, for the hand-built rustls config of [`builder`].
static EXTRA_ROOT_DERS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();

#[derive(Debug, thiserror::Error)]
pub enum CaError {
    #[error("--ca-file {}: cannot read the file", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("--ca-file {}: invalid certificate", path.display())]
    Parse {
        path: PathBuf,
        source: reqwest::Error,
    },
    #[error("--ca-file {}: no PEM certificates found", path.display())]
    NoCertificates { path: PathBuf },
    #[error("--ca-file was already loaded")]
    AlreadyInitialised,
}

/// Read `path` as a PEM bundle. Non-certificate sections (e.g. a private key)
/// are ignored; an empty result or a certificate rustls rejects is an error,
/// so a bad file fails at startup rather than on the first request.
pub fn load_ca_file(path: &Path) -> Result<Vec<Certificate>, CaError> {
    let pem = std::fs::read(path).map_err(|source| CaError::Read {
        path: path.to_owned(),
        source,
    })?;
    let parse = |source| CaError::Parse {
        path: path.to_owned(),
        source,
    };
    let certs = Certificate::from_pem_bundle(&pem).map_err(parse)?;
    if certs.is_empty() {
        return Err(CaError::NoCertificates {
            path: path.to_owned(),
        });
    }
    // reqwest only adds roots to the rustls store at build time.
    builder_with(&certs).build().map_err(parse)?;
    Ok(certs)
}

/// Make aws-lc-rs the process-wide rustls provider, so reqwest offers the post-quantum
/// hybrid key exchange (X25519MLKEM768) instead of falling back to its own `ring`.
/// Idempotent; a provider installed earlier stays.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// The aws-lc-rs provider with the post-quantum hybrid X25519MLKEM768 as its only key
/// exchange group. For our own links (controller, HA, enrollment, tunnel keys): both ends
/// are wayhouse, so nothing needs a classical fallback, and a peer that offers none fails
/// the handshake instead of silently downgrading.
pub fn hybrid_only_provider() -> CryptoProvider {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .kx_groups
        .retain(|g| g.name() == rustls::NamedGroup::X25519MLKEM768);
    assert!(
        !provider.kx_groups.is_empty(),
        "X25519MLKEM768 is compiled in"
    );
    provider
}

/// A TLS 1.3, hybrid-only client config trusting `extra` and, when `builtin_roots`, the
/// webpki roots (what reqwest's own `rustls-tls` trusts).
pub fn hybrid_client_config(
    extra: &[CertificateDer<'static>],
    builtin_roots: bool,
) -> Result<rustls::ClientConfig, rustls::Error> {
    let mut roots = rustls::RootCertStore::empty();
    if builtin_roots {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    for c in extra {
        roots.add(c.clone())?;
    }
    Ok(
        rustls::ClientConfig::builder_with_provider(Arc::new(hybrid_only_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

fn base_builder() -> ClientBuilder {
    install_crypto_provider();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::HeaderName::from_static(protocol::HEADER),
        reqwest::header::HeaderValue::from_str(&protocol::ProtocolVersion::current().to_string())
            .expect("digits and a dot are a valid header value"),
    );
    // TLS 1.3 only: 1.2 would allow a classical-only key exchange.
    let builder = Client::builder()
        .default_headers(headers)
        .min_tls_version(reqwest::tls::Version::TLS_1_3);
    env_proxies(builder, |name| std::env::var(name).ok())
}

type MakeProxy = fn(String) -> reqwest::Result<reqwest::Proxy>;

/// The proxies of the environment, never for this machine: a bearer token may go to a loopback
/// address over plain `http://` (see [`bearer`]) because it does not leave the machine, and
/// reqwest's own reading of `HTTP_PROXY` has no such exception.
fn env_proxies(mut builder: ClientBuilder, env: impl Fn(&str) -> Option<String>) -> ClientBuilder {
    let var = |name: &str| {
        env(name)
            .or_else(|| env(&name.to_lowercase()))
            .filter(|v| !v.trim().is_empty())
    };
    let direct = reqwest::NoProxy::from_string(&format!(
        "localhost,127.0.0.0/8,::1,::ffff:127.0.0.0/104,{}",
        var("NO_PROXY").unwrap_or_default()
    ));
    // The first that matches a request wins, so the catch-all comes last. Naming any proxy
    // turns reqwest's own environment lookup off.
    let kinds: [(&str, MakeProxy); 3] = [
        ("HTTP_PROXY", |u| reqwest::Proxy::http(u)),
        ("HTTPS_PROXY", |u| reqwest::Proxy::https(u)),
        ("ALL_PROXY", |u| reqwest::Proxy::all(u)),
    ];
    for (name, make) in kinds {
        // An unusable value is skipped, as reqwest does.
        if let Some(Ok(proxy)) = var(name).map(make) {
            builder = builder.proxy(proxy.no_proxy(direct.clone()));
        }
    }
    builder
}

/// A builder for talking to a third party (a registry, Consul, a resolver): TLS 1.3, the
/// built-in roots plus `extra`, the hybrid key exchange *preferred* but not required, since
/// we do not control what the other end supports. Sends the [`protocol::HEADER`] on every
/// request so a peer can refuse an incompatible major.
pub fn builder_with(extra: &[Certificate]) -> ClientBuilder {
    extra
        .iter()
        .cloned()
        .fold(base_builder(), ClientBuilder::add_root_certificate)
}

/// Load `path` (see [`load_ca_file`]) and trust it in every client built
/// through [`builder`] / [`client`] / [`external_builder`] from now on. Returns the
/// certificate count.
pub fn init_ca_file(path: &Path) -> Result<usize, CaError> {
    let certs = load_ca_file(path)?;
    let n = certs.len();
    let ders = CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|source| CaError::Read {
            path: path.to_owned(),
            source: std::io::Error::other(source),
        })?;
    // `builder()` builds its rustls config from these, so refuse a bundle it cannot use now.
    hybrid_client_config(&ders, false).map_err(|e| CaError::Read {
        path: path.to_owned(),
        source: std::io::Error::other(e),
    })?;
    EXTRA_ROOTS
        .set(certs)
        .map_err(|_| CaError::AlreadyInitialised)?;
    let _ = EXTRA_ROOT_DERS.set(ders);
    Ok(n)
}

/// [`builder_with`] plus the `--ca-file` roots.
pub fn external_builder() -> ClientBuilder {
    builder_with(EXTRA_ROOTS.get().map_or(&[], Vec::as_slice))
}

/// The drop-in for `reqwest::Client::builder()` for our own links (controller, HA peers,
/// parent): TLS 1.3 with X25519MLKEM768 as the only key exchange. Third parties use
/// [`external_builder`].
pub fn builder() -> ClientBuilder {
    let roots = EXTRA_ROOT_DERS.get().map_or(&[][..], Vec::as_slice);
    let config = hybrid_client_config(roots, true)
        .expect("roots that init_ca_file validated and a compiled-in hybrid group");
    base_builder().use_preconfigured_tls(config)
}

/// How long [`client`] tries to open a connection.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The drop-in for `reqwest::Client::new()`. A peer that takes the connection and then goes
/// silent fails the request after [`sse::IDLE_TIMEOUT`]; an answer that keeps coming, such as
/// an event stream with keep-alives, has no limit.
pub fn client() -> Client {
    builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(sse::IDLE_TIMEOUT)
        .build()
        .expect("the extra roots were validated by init_ca_file, so the client builds")
}

/// `resp`'s body, at most `max` bytes: `Err(BodyTooLarge)` the moment more
/// arrives, instead of buffering an unbounded (or endless) stream the way
/// `Response::bytes` does. A transport error is `Err(Read)`.
pub async fn read_capped(
    mut resp: reqwest::Response,
    max: usize,
) -> Result<Vec<u8>, ReadCappedError> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(ReadCappedError::Read)? {
        if out.len() + chunk.len() > max {
            return Err(ReadCappedError::TooLarge { max });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[derive(Debug, thiserror::Error)]
pub enum ReadCappedError {
    #[error("response body larger than {max} bytes")]
    TooLarge { max: usize },
    #[error("reading the response body: {}", error_chain(.0))]
    Read(reqwest::Error),
}

/// `e` followed by each of its `source()`s, joined with `": "`. A
/// `reqwest::Error`'s own `Display` stops at "error sending request for url
/// (…)", hiding the cause (a refused connection, an untrusted certificate);
/// use this wherever an HTTP error becomes text. A source whose text the
/// message already ends with (at a `": "` boundary, or the whole message) is
/// skipped, since hyper/reqwest often repeat it; a short source that merely
/// appears somewhere inside an earlier message is kept.
pub fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut next = e.source();
    while let Some(src) = next {
        let text = src.to_string();
        if out != text && !out.ends_with(&format!(": {text}")) {
            out.push_str(": ");
            out.push_str(&text);
        }
        next = src.source();
    }
    out
}

/// Compares a presented bearer token / password against the expected one in
/// time that does not depend on *where* the two first differ, so a network
/// attacker cannot recover a secret byte by byte from response timing (which
/// `==` on `str` allows: it returns at the first mismatching byte). The loop
/// always runs over the expected secret's length, so the presented value's
/// length doesn't change the timing either; a length mismatch is folded into
/// the result instead of returning early.
pub fn token_eq(presented: &str, expected: &str) -> bool {
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    let mut diff = u8::from(a.len() != b.len());
    for (i, y) in b.iter().enumerate() {
        diff |= a.get(i).copied().unwrap_or(0) ^ y;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod token_eq_tests {
    use super::token_eq;

    #[test]
    fn equal_tokens_match() {
        assert!(token_eq("secret-token", "secret-token"));
        assert!(token_eq("", ""));
    }

    #[test]
    fn different_tokens_do_not_match() {
        assert!(!token_eq("secret-tokeN", "secret-token"));
        assert!(!token_eq("Xecret-token", "secret-token"));
        assert!(!token_eq("secret", "secret-token"));
        assert!(!token_eq("secret-token-longer", "secret-token"));
        assert!(!token_eq("", "secret-token"));
        assert!(!token_eq("secret-token", ""));
        // A prefix padded with NULs must not match: the length check counts.
        assert!(!token_eq("secret\0\0\0\0\0\0", "secret"));
    }
}

#[cfg(test)]
mod version_tests {
    #[test]
    fn long_version_is_version_and_commit() {
        assert!(!super::COMMIT.is_empty());
        assert_eq!(
            super::LONG_VERSION,
            format!("{} ({})", env!("CARGO_PKG_VERSION"), super::COMMIT)
        );
    }
}

#[cfg(all(test, feature = "server"))]
mod read_capped_tests {
    use super::*;

    async fn serve(body: Vec<u8>) -> String {
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn a_body_within_the_cap_is_returned_whole() {
        let url = serve(vec![7; 1000]).await;
        let resp = client().get(url).send().await.unwrap();
        assert_eq!(read_capped(resp, 1000).await.unwrap(), vec![7; 1000]);
    }

    #[tokio::test]
    async fn a_body_past_the_cap_is_refused() {
        let url = serve(vec![7; 1001]).await;
        let resp = client().get(url).send().await.unwrap();
        assert!(matches!(
            read_capped(resp, 1000).await,
            Err(ReadCappedError::TooLarge { max: 1000 })
        ));
    }
}

#[cfg(test)]
mod client_timeout_tests {
    use std::time::Duration;

    /// A controller that takes the connection and then says nothing (hung, or a load balancer
    /// in front of a dead one) must end the request, or the caller's loop never runs again.
    #[tokio::test(start_paused = true)]
    async fn a_server_that_accepts_and_never_answers_ends_the_request() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x", silent.local_addr().unwrap());
        let sent = tokio::time::timeout(Duration::from_secs(3600), super::client().get(url).send())
            .await
            .expect("the request hung for an hour");
        assert!(sent.unwrap_err().is_timeout());
    }
}
