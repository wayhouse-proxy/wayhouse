//! A bearer token for a loopback `http://` URL must never be handed to `HTTP_PROXY`.
//!
//! The proxy settings come from the environment, so the requests run in a process of their own.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

/// Answers every request with 200 and reports its first line.
fn listener() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            tx.send(request.lines().next().unwrap_or_default().to_owned())
                .unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .unwrap();
        }
    });
    (url, rx)
}

#[tokio::test]
#[ignore = "run by the test below, with HTTP_PROXY set"]
async fn requests_with_a_proxy_in_the_environment() {
    let target = std::env::var("TEST_TARGET").unwrap();
    for client in [
        wayhouse_http::client(),
        wayhouse_http::external_builder().build().unwrap(),
    ] {
        client
            .get(&target)
            .bearer_auth("token")
            .send()
            .await
            .unwrap();
        // Elsewhere still goes to the proxy, which only has to see the tunnel asked for.
        let elsewhere = client.get("https://somewhere.invalid/elsewhere").send();
        assert!(elsewhere.await.is_err());
    }
}

#[test]
fn only_requests_that_leave_the_machine_use_the_proxy() {
    let (target, at_target) = listener();
    let (proxy, at_proxy) = listener();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "requests_with_a_proxy_in_the_environment",
            "--exact",
            "--ignored",
        ])
        .env("TEST_TARGET", format!("{target}/direct"))
        .env("HTTP_PROXY", &proxy)
        .env("HTTPS_PROXY", &proxy)
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("REQUEST_METHOD")
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&child.stdout);
    assert!(child.status.success() && out.contains("1 passed"), "{out}");
    let proxied: Vec<String> = at_proxy.try_iter().collect();
    let direct: Vec<String> = at_target.try_iter().collect();
    assert_eq!(proxied, ["CONNECT somewhere.invalid:443 HTTP/1.1"; 2]);
    assert_eq!(direct, ["GET /direct HTTP/1.1"; 2]);
}
