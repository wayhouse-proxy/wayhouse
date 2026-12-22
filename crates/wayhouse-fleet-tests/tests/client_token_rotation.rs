//! The programs that present a token follow its file: after a change they send the new value
//! without a restart. A stand-in server records what each one presents.

use std::collections::HashSet;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wayhouse_fleet_tests::{
    bin_path, build_fleet_bins, build_web_bins, free_port, wait_http_up, wait_until,
    STARTUP_TIMEOUT,
};

type Seen = Arc<Mutex<HashSet<(String, String)>>>;

/// Answers every request, with a config on `GET /config`, and records `(path, bearer)`.
async fn stand_in(config: String) -> Result<(String, Seen)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let seen = Seen::default();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (log, config) = (log.clone(), config.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head);
                let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
                let bearer = head
                    .lines()
                    .filter_map(|l| l.split_once(": "))
                    .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.trim_start_matches("Bearer ").to_owned());
                if let Some(bearer) = bearer {
                    log.lock().unwrap().insert((path.clone(), bearer));
                }
                let body = if path.split('?').next() == Some("/config") {
                    &config
                } else {
                    ""
                };
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nx-config-revision: 1\r\nconnection: close\r\n\
                     content-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    Ok((url, seen))
}

fn value(name: &str, generation: u8) -> String {
    format!("{name}-{generation}-0123456789abcdef")
}

/// The program under test, reading its token files every second.
fn start(bin: &str, args: Vec<String>) -> std::io::Result<tokio::process::Child> {
    tokio::process::Command::new(bin_path(bin))
        .args(args)
        .env("WAYHOUSE_SECRET_REFRESH_SEC", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
}

#[tokio::test]
async fn the_proxy_and_certsync_send_a_rotated_token() -> Result<()> {
    build_fleet_bins()?;
    let listen = free_port()?;
    let config = format!(
        "pools:\n  - name: p\n    targets: [\"127.0.0.1:9\"]\n    health_check:\n      type: none\n\
         listeners:\n  - name: l\n    bind: \"127.0.0.1:{listen}\"\n    pool: p\n"
    );
    let (url, seen) = stand_in(config).await?;
    let dir = tempfile::tempdir()?;
    let names = ["controller", "aggregator", "gateway"];
    let file = |name: &str| dir.path().join(name);
    let write = |generation| -> Result<()> {
        for name in names {
            std::fs::write(file(name), value(name, generation))?;
            std::fs::set_permissions(
                file(name),
                std::os::unix::fs::PermissionsExt::from_mode(0o600),
            )?;
        }
        Ok(())
    };
    write(1)?;
    let _proxy = start(
        "wayhouse",
        vec![
            format!("--controller={url}"),
            format!("--controller-token-file={}", file("controller").display()),
            format!("--aggregator={url}"),
            format!("--aggregator-token-file={}", file("aggregator").display()),
            "--aggregator-interval-sec=1".into(),
        ],
    )?;
    let _certsync = start(
        "wayhouse-certsync",
        vec![
            format!("--controller={url}"),
            format!("--token-file={}", file("gateway").display()),
            format!("--dir={}", dir.path().join("certs").display()),
            "--interval=1s".into(),
        ],
    )?;

    // The path each one calls on a timer (or keeps reconnecting to).
    let calls = [
        ("controller", "/backend-health"),
        ("aggregator", "/ingest"),
        ("gateway", "/acme/bundles"),
    ];
    for generation in [1, 2] {
        write(generation)?;
        for (name, path) in calls {
            let want = value(name, generation);
            wait_until(
                || async {
                    let seen = seen.lock().unwrap();
                    Ok(seen.iter().any(|(p, b)| p.starts_with(path) && *b == want))
                },
                Duration::from_secs(60),
                &format!("{name} token {generation} on {path}"),
            )
            .await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn the_ui_and_web_sync_follow_their_token_files() -> Result<()> {
    build_fleet_bins()?;
    build_web_bins()?;
    let (url, seen) = stand_in(String::new()).await?;
    let dir = tempfile::tempdir()?;
    let names = ["admin", "scrape", "aggregator", "controller", "password"];
    let file = |name: &str| dir.path().join(name);
    let write = |generation| -> Result<()> {
        for name in names {
            std::fs::write(file(name), value(name, generation))?;
        }
        Ok(())
    };
    write(1)?;
    let metrics = format!("127.0.0.1:{}", free_port()?);
    let listen = format!("127.0.0.1:{}", free_port()?);
    let _web_sync = start(
        "wayhouse-web-sync",
        vec![
            format!("--wayhouse-admin={url}"),
            format!("--admin-token-file={}", file("admin").display()),
            format!("--caddy-admin={}", &url["http://".len()..]),
            format!("--metrics-listen={metrics}"),
            format!("--metrics-token-file={}", file("scrape").display()),
            "--interval-sec=1".into(),
        ],
    )?;
    let ui = format!("http://{listen}");
    let _ui = start(
        "wayhouse-ui",
        vec![
            format!("--listen={listen}"),
            format!("--ui-password-file={}", file("password").display()),
            format!("--aggregator-url={url}"),
            format!("--aggregator-token-file={}", file("aggregator").display()),
            format!("--controller-url={url}"),
            format!("--controller-token-file={}", file("controller").display()),
        ],
    )?;
    wait_http_up(&format!("{ui}/healthz"), STARTUP_TIMEOUT).await?;

    let client = wayhouse_http::client();
    let login = |password: String| {
        let request = client
            .post(format!("{ui}/ui/login"))
            .header("content-type", "application/json")
            .body(format!("{{\"password\":\"{password}\"}}"));
        async move { anyhow::Ok(request.send().await?) }
    };
    for generation in [1, 2] {
        write(generation)?;
        for (name, path) in [("admin", "/web"), ("aggregator", "/fleet/subscribe")] {
            let want = value(name, generation);
            wait_until(
                || async {
                    let seen = seen.lock().unwrap();
                    Ok(seen.iter().any(|(p, b)| p.starts_with(path) && *b == want))
                },
                Duration::from_secs(60),
                &format!("{name} token {generation} on {path}"),
            )
            .await?;
        }
        // Both have been read twice by now, as the two above switched a window after that.
        let scrape = client.get(format!("http://{metrics}/metrics"));
        let scrape = scrape.bearer_auth(value("scrape", generation));
        assert_eq!(scrape.send().await?.status(), 200, "metrics {generation}");
        let session = login(value("password", generation)).await?;
        assert_eq!(session.status(), 200, "password {generation}");
        if generation > 1 {
            let old = login(value("password", generation - 1)).await?;
            assert_eq!(old.status(), 401, "the replaced password");
        }
        let cookie = session.headers()["set-cookie"].to_str()?;
        let cookie = cookie.split(';').next().unwrap_or("").to_owned();
        // A request the browser causes carries the controller token of the moment.
        let want = value("controller", generation);
        wait_until(
            || async {
                let config = client.get(format!("{ui}/api/config"));
                config.header("cookie", &cookie).send().await?;
                let seen = seen.lock().unwrap();
                Ok(seen.iter().any(|(p, b)| p == "/config" && *b == want))
            },
            Duration::from_secs(30),
            "the controller token on /config",
        )
        .await?;
    }
    Ok(())
}
