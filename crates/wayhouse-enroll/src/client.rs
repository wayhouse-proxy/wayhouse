//! The redeem client. TLS is required except to a loopback host, and the server is pinned by a
//! SHA-256 of its leaf certificate or by a CA file, so the code is never sent to an unverified
//! peer. `http://` to a non-loopback host is refused before any connection.

use std::path::PathBuf;
use std::sync::Arc;

use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    verify_tls12_signature, verify_tls13_signature, CryptoProvider,
};
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme,
};

use crate::{Code, RedeemRequest, RedeemResponse, Role};

#[derive(Debug, Clone)]
pub enum Pin {
    /// SHA-256 of the server's leaf certificate (DER).
    Fingerprint([u8; 32]),
    /// A PEM file of the CA(s) to trust instead of the built-in roots.
    CaFile(PathBuf),
}

#[derive(Debug, thiserror::Error)]
pub enum EnrollError {
    #[error("the controller URL must be https:// (http:// is only accepted for a loopback host)")]
    PlainHttp,
    #[error(
        "an https:// controller needs its certificate fingerprint (--pin) or CA (--controller-ca)"
    )]
    NoPin,
    #[error("not a valid controller URL")]
    BadUrl,
    #[error("the controller URL must not contain a user name or password")]
    UrlUserInfo,
    #[error("not a SHA-256 fingerprint: expected 64 hex digits, optionally colon-separated")]
    BadFingerprint,
    #[error("--controller-ca: {0}")]
    Ca(String),
    #[error("could not reach the controller: {0}")]
    Connect(String),
    #[error("the controller refused the code (wrong, expired, already used or revoked)")]
    Refused,
    #[error("the controller answered {0}")]
    Status(u16),
    #[error("the controller sent an unusable answer")]
    BadAnswer,
}

/// Parses `sha256:ab:cd..`, `AB:CD..` or bare hex.
pub fn parse_fingerprint(s: &str) -> Result<[u8; 32], EnrollError> {
    let s = s.trim();
    let s = s.strip_prefix("sha256:").unwrap_or(s);
    let hex: String = s.chars().filter(|c| *c != ':').collect();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(EnrollError::BadFingerprint);
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
            .map_err(|_| EnrollError::BadFingerprint)?;
    }
    Ok(out)
}

fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The parsed URL when it may carry a code: `https`, or `http` to loopback. Everything after
/// this works on the parsed URL (its scheme is lowercase, surrounding blanks are gone), never
/// on the text the operator typed.
fn check_url(url: &str) -> Result<reqwest::Url, EnrollError> {
    let u = reqwest::Url::parse(url).map_err(|_| EnrollError::BadUrl)?;
    if !u.username().is_empty() || u.password().is_some() {
        return Err(EnrollError::UrlUserInfo);
    }
    match (u.scheme(), u.host_str()) {
        ("https", Some(_)) => Ok(u),
        ("http", Some(h)) if is_loopback(h) => Ok(u),
        ("http", Some(_)) => Err(EnrollError::PlainHttp),
        _ => Err(EnrollError::BadUrl),
    }
}

/// The controller URL as it is used and stored: parsed (lowercase scheme and host, no
/// surrounding blanks, no trailing `/`) and checked like [`redeem`] checks it. What `enroll`
/// writes into the node's files, and so into a unit, is this form, never the typed text.
pub fn normalize_url(url: &str) -> Result<String, EnrollError> {
    Ok(check_url(url)?.as_str().trim_end_matches('/').to_owned())
}

/// Accepts exactly one certificate, whatever its names or chain; handshake signatures are still
/// verified, so the peer must hold the key of the pinned certificate.
#[derive(Debug)]
struct PinVerifier {
    pin: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        use sha2::{Digest, Sha256};
        let got: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        // Public data, so a plain compare is fine.
        if got == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(
                "the controller's certificate does not match the pinned fingerprint".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn http_client(pin: Option<&Pin>, https: bool) -> Result<reqwest::Client, EnrollError> {
    let b = match pin {
        // Loopback http needs no pin; anything else was already refused by `check_url`.
        None if !https => reqwest::Client::builder(),
        None => return Err(EnrollError::NoPin),
        Some(Pin::Fingerprint(fp)) => {
            // Our own link: TLS 1.3 with the hybrid key exchange as the only group.
            let provider = Arc::new(wayhouse_http::hybrid_only_provider());
            let cfg = ClientConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(&[&tokio_rustls::rustls::version::TLS13])
                .map_err(|e| EnrollError::Connect(e.to_string()))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinVerifier { pin: *fp, provider }))
                .with_no_client_auth();
            reqwest::Client::builder().use_preconfigured_tls(cfg)
        }
        Some(Pin::CaFile(path)) => {
            // Validates the file (and its error text); only this CA is trusted, so a pinned
            // controller is not also reachable via a public root.
            wayhouse_http::load_ca_file(path).map_err(|e| EnrollError::Ca(e.to_string()))?;
            let ders = CertificateDer::pem_file_iter(path)
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .map_err(|e| EnrollError::Ca(e.to_string()))?;
            let cfg = wayhouse_http::hybrid_client_config(&ders, false)
                .map_err(|e| EnrollError::Ca(e.to_string()))?;
            reqwest::Client::builder().use_preconfigured_tls(cfg)
        }
    };
    // Plain http only ever goes to loopback, in the clear, with the one-time code: no
    // `HTTP_PROXY` may see it, pinned or not.
    let b = if https { b } else { b.no_proxy() };
    // TLS 1.3 only (a preconfigured pin config above sets its own): 1.2 allows a classical-only
    // key exchange.
    b.min_tls_version(reqwest::tls::Version::TLS_1_3)
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| EnrollError::Connect(e.to_string()))
}

/// Redeems `code` as `role`. Nothing is sent unless the URL and pin are acceptable; a failed
/// pin check aborts the handshake before the request body (the code) leaves this process.
pub async fn redeem(
    controller_url: &str,
    pin: Option<&Pin>,
    code: &Code,
    role: Role,
    name: Option<&str>,
) -> Result<RedeemResponse, EnrollError> {
    let url = check_url(controller_url)?;
    let client = http_client(pin, url.scheme() == "https")?;
    let body = RedeemRequest {
        code: code.expose().to_string(),
        role,
        name: name.map(str::to_owned),
    };
    let resp = client
        .post(format!("{}/enroll", url.as_str().trim_end_matches('/')))
        .json(&body)
        .send()
        .await
        .map_err(|e| EnrollError::Connect(wayhouse_http::error_chain(&e)))?;
    match resp.status().as_u16() {
        200 => {
            let r: RedeemResponse = resp.json().await.map_err(|_| EnrollError::BadAnswer)?;
            // The answer must be for the role asked and carry only that role's files.
            let ok = r.role == role
                && name.is_none_or(|n| n == r.name)
                && r.files
                    .keys()
                    .all(|k| role.grant_files().contains(&k.as_str()));
            if ok {
                Ok(r)
            } else {
                Err(EnrollError::BadAnswer)
            }
        }
        401 | 403 | 404 | 410 | 429 => Err(EnrollError::Refused),
        s => Err(EnrollError::Status(s)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_refused_except_to_loopback() {
        for ok in [
            "https://c.example",
            "http://127.0.0.1:9901",
            "http://localhost",
            "http://[::1]:1",
        ] {
            assert!(check_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://c.example",
            "http://10.0.0.5:9901",
            "ftp://x",
            "nonsense",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_url_that_is_used_and_stored_is_the_parsed_one() {
        for (typed, parsed) in [
            ("HTTPS://C.Example", "https://c.example"),
            (" https://c.example:9901/ ", "https://c.example:9901"),
            ("http://127.0.0.1:1/", "http://127.0.0.1:1"),
        ] {
            assert_eq!(normalize_url(typed).unwrap(), parsed, "{typed:?}");
        }
        // User info would end up in a 0644 unit and in `ps`.
        for bad in ["https://user:pw@c.example", "https://user@c.example"] {
            assert!(
                matches!(normalize_url(bad), Err(EnrollError::UrlUserInfo)),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn loopback_http_ignores_the_proxy_environment_pinned_or_not() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut c, _) = l.accept().await.unwrap();
            let _ = c.read(&mut [0u8; 1024]).await;
            let _ = c
                .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n")
                .await;
        });
        // A proxy nobody listens on: a client that used it could not reach the server.
        std::env::set_var("HTTP_PROXY", "http://127.0.0.1:1");
        std::env::set_var("http_proxy", "http://127.0.0.1:1");
        let pin = Pin::Fingerprint([0; 32]);
        let e = redeem(&url, Some(&pin), &Code::generate(), Role::Agent, None)
            .await
            .err()
            .unwrap();
        assert!(matches!(e, EnrollError::Refused), "{e}");
    }

    #[tokio::test]
    async fn an_https_url_in_any_spelling_still_needs_a_pin() {
        let code = Code::generate();
        for url in [
            "HTTPS://c.example",
            " https://c.example",
            "Https://c.example ",
        ] {
            let e = redeem(url, None, &code, Role::Agent, None)
                .await
                .err()
                .unwrap();
            assert!(matches!(e, EnrollError::NoPin), "{url:?}: {e}");
        }
    }

    #[tokio::test]
    async fn an_https_controller_without_a_pin_is_refused_before_any_connection() {
        let code = Code::generate();
        let e = redeem("https://c.example", None, &code, Role::Agent, None)
            .await
            .err()
            .unwrap();
        assert!(matches!(e, EnrollError::NoPin), "{e}");
        let e = redeem("http://c.example", None, &code, Role::Agent, None)
            .await
            .err()
            .unwrap();
        assert!(matches!(e, EnrollError::PlainHttp), "{e}");
    }

    #[test]
    fn fingerprints_parse_in_the_usual_spellings() {
        let hex = "ab".repeat(32);
        let colons = vec!["AB"; 32].join(":");
        assert_eq!(parse_fingerprint(&hex).unwrap(), [0xab; 32]);
        assert_eq!(
            parse_fingerprint(&format!("sha256:{colons}")).unwrap(),
            [0xab; 32]
        );
        assert!(parse_fingerprint("abcd").is_err());
    }

    // --- the handshake is TLS 1.3 with the hybrid key exchange, whichever pin is used ---

    use tokio_rustls::rustls::{self, crypto::aws_lc_rs::kx_group};

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../wayhouse-http/tests/fixtures")
            .join(name)
    }

    /// A TLS server on the fixture leaf that answers every request with 401.
    async fn tls_server(
        version: &'static rustls::SupportedProtocolVersion,
        only_kx: Option<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let chain: Vec<_> = CertificateDer::pem_file_iter(fixture("leaf.pem"))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let key = rustls::pki_types::PrivateKeyDer::from_pem_file(fixture("leaf.key")).unwrap();
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        if let Some(kx) = only_kx {
            provider.kx_groups = vec![kx];
        }
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[version])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://localhost:{}", l.local_addr().unwrap().port());
        tokio::spawn(async move {
            loop {
                let (tcp, _) = l.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acceptor.accept(tcp).await {
                        let _ = tls.read(&mut [0u8; 1024]).await;
                        let _ = tls
                            .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n")
                            .await;
                    }
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn redeeming_needs_tls_1_3_with_the_hybrid_key_exchange_under_either_pin() {
        use sha2::{Digest, Sha256};
        let leaf = CertificateDer::from_pem_file(fixture("leaf.pem")).unwrap();
        let pins = [
            Pin::Fingerprint(Sha256::digest(leaf.as_ref()).into()),
            Pin::CaFile(fixture("ca.pem")),
        ];
        let code = Code::generate();
        for pin in &pins {
            let try_redeem = |url: String| {
                let code = &code;
                async move { redeem(&url, Some(pin), code, Role::Agent, None).await }
            };
            // TLS 1.2 and a classical-only TLS 1.3 server: the handshake fails.
            for (version, kx) in [
                (&rustls::version::TLS12, None),
                (&rustls::version::TLS13, Some(kx_group::X25519)),
            ] {
                let e = try_redeem(tls_server(version, kx).await)
                    .await
                    .err()
                    .unwrap();
                assert!(matches!(e, EnrollError::Connect(_)), "{pin:?}: {e}");
            }
            // The control: TLS 1.3 with the hybrid reaches the server, which says 401.
            let url = tls_server(&rustls::version::TLS13, Some(kx_group::X25519MLKEM768)).await;
            let e = try_redeem(url).await.err().unwrap();
            assert!(matches!(e, EnrollError::Refused), "{pin:?}: {e}");
        }
    }
}
