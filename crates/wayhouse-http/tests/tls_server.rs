//! Native TLS: `TlsListener` under a real `axum::serve`, loopback only.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::rustls::{self, pki_types::pem::PemObject as _};
use wayhouse_http::tls::{spawn_reloader, HandshakeLimits, ReloadingCert, TlsFiles, TlsListener};
use wayhouse_http::{builder_with, load_ca_file};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

async fn serve(files: TlsFiles) -> (SocketAddr, Arc<ReloadingCert>) {
    serve_with(files, HandshakeLimits::default()).await
}

async fn serve_with(files: TlsFiles, limits: HandshakeLimits) -> (SocketAddr, Arc<ReloadingCert>) {
    let cert = ReloadingCert::new(files).unwrap();
    let listener = TlsListener::bind_with("127.0.0.1:0".parse().unwrap(), cert.clone(), limits)
        .await
        .unwrap();
    let addr = axum::serve::Listener::local_addr(&listener).unwrap();
    let app = Router::new().route("/", get(|| async { "ok" }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, cert)
}

fn fixture_files() -> TlsFiles {
    TlsFiles::new(fixture("leaf.pem"), fixture("leaf.key"))
}

async fn get_ok(ca: &str, addr: SocketAddr) {
    let client = builder_with(&load_ca_file(&fixture(ca)).unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let resp = client
        .get(format!("https://localhost:{}/", addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "ok");
}

#[tokio::test]
async fn serves_https_to_a_client_that_trusts_the_ca() {
    let (addr, _) = serve(fixture_files()).await;
    get_ok("ca.pem", addr).await;
}

/// `leaf3` is signed by an intermediate that only `ca3` signed: a client trusting
/// `ca3` alone verifies it only if the server sends the intermediate as well.
#[tokio::test]
async fn serves_a_chain_file() {
    let dir = tempfile::tempdir().unwrap();
    let chain = dir.path().join("chain.pem");
    let mut pem = std::fs::read(fixture("leaf3.pem")).unwrap();
    pem.extend(std::fs::read(fixture("inter.pem")).unwrap());
    std::fs::write(&chain, pem).unwrap();
    let (addr, cert) = serve(TlsFiles::new(chain, fixture("leaf3.key"))).await;
    assert_eq!(cert.current().cert.len(), 2);
    get_ok("ca3.pem", addr).await;

    // The control: leaf only, and the same client cannot verify it.
    let (addr, _) = serve(TlsFiles::new(fixture("leaf3.pem"), fixture("leaf3.key"))).await;
    let client = builder_with(&load_ca_file(&fixture("ca3.pem")).unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let err = client
        .get(format!("https://localhost:{}/", addr.port()))
        .send()
        .await
        .expect_err("verified a leaf without its intermediate");
    let chain = wayhouse_http::error_chain(&err);
    assert!(chain.contains("UnknownIssuer"), "{chain}");
}

#[tokio::test]
async fn a_stalled_handshake_does_not_block_others() {
    let (addr, _) = serve(fixture_files()).await;
    let _stalled = TcpStream::connect(addr).await.unwrap(); // never says hello
    tokio::time::timeout(Duration::from_secs(2), get_ok("ca.pem", addr))
        .await
        .expect("a second client was blocked behind the stalled handshake");
}

#[tokio::test]
async fn plain_http_on_the_tls_port_does_not_break_the_server() {
    let (addr, _) = serve(fixture_files()).await;
    let mut plain = TcpStream::connect(addr).await.unwrap();
    plain
        .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
        .await
        .unwrap();
    // The server drops that connection (EOF or reset, either is fine), rather than
    // leaving it open.
    let mut buf = Vec::new();
    let _eof_or_reset = tokio::time::timeout(Duration::from_secs(2), plain.read_to_end(&mut buf))
        .await
        .expect("the plain-HTTP connection was left open");
    get_ok("ca.pem", addr).await;
}

#[tokio::test]
async fn the_reloader_picks_up_new_files() {
    let dir = tempfile::tempdir().unwrap();
    let files = TlsFiles::new(dir.path().join("cert.pem"), dir.path().join("key.pem"));
    std::fs::copy(fixture("leaf.pem"), &files.cert).unwrap();
    std::fs::copy(fixture("leaf.key"), &files.key).unwrap();
    let (addr, cert) = serve(files.clone()).await;
    let _reloader = spawn_reloader(cert, Duration::from_millis(100));
    // No wait for the mtime to move on: the stamp also compares size (leaf2.pem is
    // longer than leaf.pem) and ctime.
    std::fs::copy(fixture("leaf2.pem"), &files.cert).unwrap();
    std::fs::copy(fixture("leaf2.key"), &files.key).unwrap();

    let client = builder_with(&load_ca_file(&fixture("ca2.pem")).unwrap())
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let url = format!("https://localhost:{}/", addr.port());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match client.get(&url).send().await {
            Ok(resp) if resp.status() == 200 => return,
            _ if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            other => panic!("the rotated certificate was never served: {other:?}"),
        }
    }
}

/// The listener offers ALPN `h2`, so it must speak HTTP/2 when a client picks
/// it (curl, browsers, Go clients do). Raw check: send the HTTP/2 preface and an
/// empty SETTINGS frame; an HTTP/2 server answers with its own SETTINGS frame
/// (type 0x4). Run with `-p wayhouse-http` alone, where no other crate's features can
/// switch HTTP/2 on behind this crate's back.
#[tokio::test]
async fn speaks_http2_when_alpn_picks_it() {
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
    use tokio_rustls::rustls::{crypto::aws_lc_rs, ClientConfig, RootCertStore};

    let (addr, _) = serve(fixture_files()).await;
    let mut roots = RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(fixture("ca.pem")).unwrap() {
        roots.add(c.unwrap()).unwrap();
    }
    let mut config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let tcp = TcpStream::connect(addr).await.unwrap();
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
    tls.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .unwrap();
    tls.write_all(&[0, 0, 0, 0x4, 0, 0, 0, 0, 0]).await.unwrap(); // empty SETTINGS
    let mut header = [0u8; 9];
    tokio::time::timeout(Duration::from_secs(2), tls.read_exact(&mut header))
        .await
        .expect("no HTTP/2 answer within 2 s")
        .expect("the server closed the connection instead of speaking HTTP/2");
    assert_eq!(header[3], 0x4, "first frame is not SETTINGS: {header:?}");
}

/// A connection from `src` (any 127.0.0.0/8 address works on Linux loopback) that
/// never says hello.
async fn idle_from(src: &str, addr: SocketAddr) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(format!("{src}:0").parse().unwrap()).unwrap();
    socket.connect(addr).await.unwrap()
}

/// Whether the server closed `conn` (EOF or reset) within `within`.
async fn closed_within(conn: &mut TcpStream, within: Duration) -> bool {
    let mut buf = [0u8; 1];
    matches!(
        tokio::time::timeout(within, conn.read(&mut buf)).await,
        Ok(Ok(0)) | Ok(Err(_))
    )
}

fn limits(max_pending: usize, max_pending_per_source: usize) -> HandshakeLimits {
    HandshakeLimits {
        max_pending,
        max_pending_per_source,
        ..HandshakeLimits::default()
    }
}

#[tokio::test]
async fn a_source_over_its_cap_is_closed_while_others_get_in() {
    let (addr, _) = serve_with(fixture_files(), limits(64, 2)).await;
    let mut first = idle_from("127.0.0.3", addr).await;
    let mut second = idle_from("127.0.0.3", addr).await;
    let mut third = idle_from("127.0.0.3", addr).await;
    assert!(
        closed_within(&mut third, Duration::from_secs(2)).await,
        "a third pending handshake from one source was kept"
    );
    assert!(!closed_within(&mut first, Duration::from_millis(200)).await);
    assert!(!closed_within(&mut second, Duration::from_millis(200)).await);
    // 127.0.0.1 is another source: the real client gets in.
    get_ok("ca.pem", addr).await;
}

#[tokio::test]
async fn at_the_global_cap_the_oldest_pending_handshake_is_dropped() {
    let (addr, _) = serve_with(fixture_files(), limits(2, 16)).await;
    let mut oldest = idle_from("127.0.0.4", addr).await;
    // Let the server admit it before the next one, so "oldest" is well defined.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut middle = idle_from("127.0.0.5", addr).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut newest = idle_from("127.0.0.6", addr).await;
    assert!(
        closed_within(&mut oldest, Duration::from_secs(2)).await,
        "the oldest pending handshake was kept past the global cap"
    );
    assert!(!closed_within(&mut newest, Duration::from_millis(200)).await);
    // A real client is never refused at the cap: it evicts `middle`.
    tokio::time::timeout(Duration::from_secs(3), get_ok("ca.pem", addr))
        .await
        .expect("a real client was locked out at the global cap");
    assert!(closed_within(&mut middle, Duration::from_secs(2)).await);
}

#[tokio::test]
async fn a_silent_client_is_dropped_at_the_client_hello_deadline() {
    let limits = HandshakeLimits {
        client_hello_timeout: Duration::from_millis(300),
        ..HandshakeLimits::default()
    };
    let (addr, _) = serve_with(fixture_files(), limits).await;
    let mut silent = idle_from("127.0.0.7", addr).await;
    assert!(
        closed_within(&mut silent, Duration::from_secs(3)).await,
        "a client that never sent a ClientHello was kept past the deadline"
    );
    get_ok("ca.pem", addr).await;
}

#[tokio::test]
async fn finished_handshakes_free_their_slot() {
    // One pending handshake per source: three clients in a row from 127.0.0.1
    // each need the previous one's slot back.
    let (addr, _) = serve_with(fixture_files(), limits(64, 1)).await;
    for _ in 0..3 {
        get_ok("ca.pem", addr).await;
    }
}

/// A TLS connection from `src` with its handshake finished and nothing sent since.
async fn shaken_from(src: &str, addr: SocketAddr) -> Option<impl AsyncReadExt + Unpin> {
    let mut roots = rustls::RootCertStore::empty();
    let ca = std::fs::read(fixture("ca.pem")).unwrap();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(&ca) {
        roots.add(c.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect("localhost".try_into().unwrap(), idle_from(src, addr).await)
        .await
        .ok()
}

#[tokio::test]
async fn finished_handshakes_waiting_for_a_free_connection_stay_bounded() {
    let cert = ReloadingCert::new(fixture_files()).unwrap();
    let listener = TlsListener::bind_with("127.0.0.1:0".parse().unwrap(), cert, limits(4, 200))
        .await
        .unwrap();
    let addr = axum::serve::Listener::local_addr(&listener).unwrap();
    // Nobody takes a connection, like a server at its connection cap. 64 fit the ready queue.
    let _listener = listener;
    let mut open = Vec::new();
    for i in 0..90 {
        open.extend(shaken_from(&format!("127.0.1.{}", i / 40 + 1), addr).await);
    }
    let mut kept = 0;
    for conn in &mut open {
        let read = tokio::time::timeout(Duration::from_millis(20), conn.read_u8()).await;
        kept += usize::from(read.is_err());
    }
    assert!(kept <= 64 + 4, "{kept} connections wait without a limit");
}

#[test]
fn the_default_limits() {
    let d = HandshakeLimits::default();
    assert_eq!(d.client_hello_timeout, Duration::from_secs(3));
    assert_eq!(d.handshake_timeout, wayhouse_http::tls::HANDSHAKE_TIMEOUT);
    assert_eq!(d.max_pending, 512);
    assert_eq!(d.max_pending_per_source, 16);
    assert_eq!(d.new_per_source_per_sec, 20.0);
    assert_eq!(d.new_per_source_burst, 64);
}

#[tokio::test]
async fn a_source_over_its_connect_rate_is_closed_while_others_get_in() {
    let limits = HandshakeLimits {
        new_per_source_per_sec: 0.1,
        new_per_source_burst: 2,
        ..HandshakeLimits::default()
    };
    let (addr, _) = serve_with(fixture_files(), limits).await;
    let mut first = idle_from("127.0.0.9", addr).await;
    let mut second = idle_from("127.0.0.9", addr).await;
    let mut third = idle_from("127.0.0.9", addr).await;
    assert!(
        closed_within(&mut third, Duration::from_secs(2)).await,
        "a connect past the source's burst was kept"
    );
    assert!(!closed_within(&mut first, Duration::from_millis(200)).await);
    assert!(!closed_within(&mut second, Duration::from_millis(200)).await);
    // 127.0.0.1 is another source with its own bucket.
    get_ok("ca.pem", addr).await;
}

/// Handshake as a client that offers only `groups` and report the key exchange group
/// the server picked.
async fn negotiated_group(
    addr: SocketAddr,
    groups: Vec<&'static dyn tokio_rustls::rustls::crypto::SupportedKxGroup>,
) -> Result<tokio_rustls::rustls::NamedGroup, std::io::Error> {
    use tokio_rustls::rustls::{self, crypto::aws_lc_rs, pki_types::pem::PemObject};
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls::pki_types::CertificateDer::pem_file_iter(fixture("ca.pem")).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = groups;
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(addr).await?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect("localhost".try_into().unwrap(), tcp)
        .await?;
    Ok(tls
        .get_ref()
        .1
        .negotiated_key_exchange_group()
        .unwrap()
        .name())
}

/// Our own listeners take the hybrid and nothing else: a client without it fails the
/// handshake instead of falling back to a classical group.
#[tokio::test]
async fn a_fleet_listener_refuses_a_client_without_the_post_quantum_hybrid() {
    use tokio_rustls::rustls::{crypto::aws_lc_rs::kx_group, NamedGroup};
    let (addr, _) = serve(fixture_files()).await;
    let pq = negotiated_group(addr, vec![kx_group::X25519MLKEM768]).await;
    assert_eq!(pq.unwrap(), NamedGroup::X25519MLKEM768);
    assert!(negotiated_group(addr, vec![kx_group::X25519])
        .await
        .is_err());
}

/// The console listener (browsers) prefers the hybrid and still takes a classical client.
#[tokio::test]
async fn a_public_listener_prefers_the_hybrid_but_takes_a_classical_client() {
    use tokio_rustls::rustls::{crypto::aws_lc_rs::kx_group, NamedGroup};
    let (addr, _) = serve_with(fixture_files(), HandshakeLimits::default().public_facing()).await;
    let pq = negotiated_group(addr, vec![kx_group::X25519MLKEM768]).await;
    assert_eq!(pq.unwrap(), NamedGroup::X25519MLKEM768);
    let classical = negotiated_group(addr, vec![kx_group::X25519]).await;
    assert_eq!(classical.unwrap(), NamedGroup::X25519);
}

/// The outbound side: a client from `builder_with` offers the hybrid first, so it
/// connects to a server that accepts nothing else.
#[tokio::test]
async fn outbound_client_offers_the_post_quantum_hybrid() {
    use tokio_rustls::rustls::{
        self, crypto::aws_lc_rs, pki_types::pem::PemObject, pki_types::CertificateDer,
        pki_types::PrivateKeyDer,
    };
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    let chain = CertificateDer::pem_file_iter(fixture("leaf.pem"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(fixture("leaf.key")).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = [0u8; 1024];
                let _ = tls.read(&mut buf).await;
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    let client = builder_with(&load_ca_file(&fixture("ca.pem")).unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let resp = client
        .get(format!("https://localhost:{port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.text().await.unwrap(), "ok");
}

fn client_config(versions: &[&'static rustls::SupportedProtocolVersion]) -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    let pem = std::fs::read(fixture("ca.pem")).unwrap();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(&pem) {
        roots.add(c.unwrap()).unwrap();
    }
    rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(versions)
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth()
}

async fn handshake(
    addr: SocketAddr,
    config: rustls::ClientConfig,
) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await?;
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
}

#[tokio::test]
async fn refuses_a_tls_1_2_only_client() {
    let (addr, _) = serve(fixture_files()).await;
    let err = handshake(addr, client_config(&[&rustls::version::TLS12]))
        .await
        .unwrap_err();
    assert!(err.to_string().to_lowercase().contains("version"), "{err}");
}

#[tokio::test]
async fn negotiates_tls_1_3_with_the_hybrid_post_quantum_group() {
    let (addr, _) = serve(fixture_files()).await;
    let tls = handshake(addr, client_config(&[&rustls::version::TLS13]))
        .await
        .unwrap();
    let conn = tls.get_ref().1;
    assert_eq!(
        conn.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    assert_eq!(
        conn.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::X25519MLKEM768
    );
}

/// A server that only speaks TLS 1.2 (the fixture leaf), to check what our clients refuse.
async fn tls12_only_server() -> SocketAddr {
    raw_server(&rustls::version::TLS12, None).await
}

/// A server on the fixture leaf with the given version and, when set, only that key exchange group.
async fn raw_server(
    version: &'static rustls::SupportedProtocolVersion,
    only_kx: Option<&'static dyn rustls::crypto::SupportedKxGroup>,
) -> SocketAddr {
    let cert_pem = std::fs::read(fixture("leaf.pem")).unwrap();
    let chain: Vec<_> = rustls::pki_types::CertificateDer::pem_slice_iter(&cert_pem)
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let _ = tls.read(&mut [0u8; 1024]).await;
                    let _ = tls
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await;
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn our_client_refuses_a_tls_1_2_only_server() {
    let addr = tls12_only_server().await;
    let client = builder_with(&load_ca_file(&fixture("ca.pem")).unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let res = client
        .get(format!("https://localhost:{}/", addr.port()))
        .send()
        .await;
    assert!(res.is_err(), "a TLS 1.2 server must not be reachable");
}

/// `wayhouse_http::builder()` (our own links) takes the hybrid only; `external_builder()`
/// (third parties) still reaches a classical-only server.
async fn get_via(
    b: reqwest::ClientBuilder,
    addr: SocketAddr,
) -> reqwest::Result<reqwest::Response> {
    let url = format!("https://localhost:{}/", addr.port());
    b.timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .get(url)
        .send()
        .await
}

#[tokio::test]
async fn internal_clients_need_the_hybrid_and_external_ones_do_not() {
    use rustls::crypto::aws_lc_rs::kx_group;
    let _ = wayhouse_http::init_ca_file(&fixture("ca.pem"));
    let classical = raw_server(&rustls::version::TLS13, Some(kx_group::X25519)).await;
    assert!(get_via(wayhouse_http::builder(), classical).await.is_err());
    assert!(get_via(wayhouse_http::external_builder(), classical)
        .await
        .is_ok());

    let hybrid = raw_server(&rustls::version::TLS13, Some(kx_group::X25519MLKEM768)).await;
    assert!(get_via(wayhouse_http::builder(), hybrid).await.is_ok());
}
