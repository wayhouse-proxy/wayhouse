//! The programs that present a token follow its file: after a change they send the new value
//! without a restart. A stand-in server records what each one presents.

use std::collections::HashSet;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wayhouse_fleet_tests::{bin_path, build_fleet_bins, free_port, wait_until};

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
    let start = |bin: &str, args: Vec<String>| {
        tokio::process::Command::new(bin_path(bin))
            .args(args)
            .env("WAYHOUSE_SECRET_REFRESH_SEC", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
    };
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
