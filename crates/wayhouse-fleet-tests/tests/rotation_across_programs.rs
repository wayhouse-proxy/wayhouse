//! A token shared by several running programs changes without any request failing: the holders
//! take it at different times, one is restarted in the middle, and an HA cluster takes it node by
//! node. The values come from a stand-in for Vault's KV engine and from files.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wayhouse_fleet_tests::{
    build_fleet_bins, build_web_bins, free_port, minimal_wayhouse_config, spawn_controller_env,
    wait_http_up, wait_until, Proc, STARTUP_TIMEOUT,
};

/// Every program reads its secrets once a second, so it signs with the old value for 5 s after it
/// saw the new one and accepts the old one for 10 s.
const REFRESH: &str = "1";

/// Less than the 4 s the holders of a token have to all get the new one.
const STAGGER: Duration = Duration::from_secs(3);

fn value(role: &str, generation: u8) -> String {
    format!("{role}-{generation}-0123456789abcdef")
}

type Secrets = Arc<Mutex<HashMap<String, String>>>;

/// Answers KV version 2 reads of `kv/<name>`, field `token`.
async fn stand_in_vault(secrets: Secrets) -> Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let secrets = secrets.clone();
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
                let path = head.split_whitespace().nth(1).unwrap_or("");
                let name = path.strip_prefix("/v1/kv/data/").unwrap_or("");
                let found = secrets.lock().unwrap().get(name).cloned();
                let (status, body) = match found {
                    Some(v) => (
                        "200 OK",
                        format!(r#"{{"data":{{"data":{{"token":"{v}"}}}}}}"#),
                    ),
                    None => ("404 Not Found", String::new()),
                };
                let answer = format!(
                    "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    Ok(url)
}

/// The scoped tokens a controller with an admin token must have; they stay as they are.
fn other_roles() -> Vec<String> {
    ["proxy", "agent"]
        .iter()
        .flat_map(|role| [format!("--{role}-token"), value(role, 1)])
        .collect()
}

fn reference(name: &str) -> String {
    format!("vault://kv/{name}#token")
}

#[tokio::test]
async fn a_token_in_vault_changes_across_programs_without_a_failed_request() -> Result<()> {
    build_fleet_bins()?;
    build_web_bins()?;
    // One secret per holder, so the test decides who has the new value when.
    let holders = [
        ("controller", "admin"),
        ("ui-controller", "admin"),
        ("aggregator", "fleet"),
        ("ui-aggregator", "fleet"),
        ("ui-password", "password"),
    ];
    let secrets = Secrets::default();
    let set = |names: &[&str], generation| {
        for (name, role) in holders {
            if names.contains(&name) {
                let mut all = secrets.lock().unwrap();
                all.insert(name.to_owned(), value(role, generation));
            }
        }
    };
    let servers = ["controller", "aggregator"];
    let clients = ["ui-controller", "ui-aggregator"];
    set(&servers, 1);
    set(&clients, 1);
    set(&["ui-password"], 1);
    let env = [
        (
            "WAYHOUSE_VAULT_ADDR",
            stand_in_vault(secrets.clone()).await?,
        ),
        ("WAYHOUSE_VAULT_TOKEN", "the-login".to_owned()),
        ("WAYHOUSE_SECRET_REFRESH_SEC", REFRESH.to_owned()),
    ];

    let dir = tempfile::tempdir()?;
    let ports = (0..3).map(|_| free_port()).collect::<Result<Vec<_>>>()?;
    let controller_url = format!("http://127.0.0.1:{}", ports[0]);
    let aggregator_url = format!("http://127.0.0.1:{}", ports[1]);
    let ui_url = format!("http://127.0.0.1:{}", ports[2]);
    let controller = || {
        let mut args = vec!["--auth-token-file".to_owned(), reference("controller")];
        args.extend(other_roles());
        spawn_controller_env(dir.path(), &format!("127.0.0.1:{}", ports[0]), &args, &env)
    };
    let program = |name: &'static str, args: &[String]| Proc::spawn_in_env(None, name, args, &env);
    let ui_args = [
        format!("--listen=127.0.0.1:{}", ports[2]),
        format!("--ui-password-file={}", reference("ui-password")),
        format!("--controller-url={controller_url}"),
        format!("--controller-token-file={}", reference("ui-controller")),
        format!("--aggregator-url={aggregator_url}"),
        format!("--aggregator-token-file={}", reference("ui-aggregator")),
    ];
    let mut controller_proc = controller()?;
    let _aggregator = program(
        "wayhouse-aggregator",
        &[
            format!("--listen=127.0.0.1:{}", ports[1]),
            format!("--auth-token-file={}", reference("aggregator")),
            "--ingest-token".to_owned(),
            value("ingest", 1),
        ],
    )?;
    let mut ui = program("wayhouse-ui", &ui_args)?;
    for url in [&controller_url, &aggregator_url, &ui_url] {
        if let Err(e) = wait_http_up(&format!("{url}/healthz"), Duration::from_secs(10)).await {
            panic!(
                "{e}\nC:{}\nA:{}\nU:{}",
                controller_proc.log(),
                _aggregator.log(),
                ui.log()
            );
        }
    }

    let client = wayhouse_http::client();
    let login = || async {
        let request = client
            .post(format!("{ui_url}/ui/login"))
            .header("content-type", "application/json")
            .body(format!("{{\"password\":\"{}\"}}", value("password", 1)));
        let response = request.send().await?;
        ensure!(response.status() == 200, "login: {}", response.status());
        let cookie = response.headers()["set-cookie"].to_str()?;
        Ok(cookie.split(';').next().unwrap_or("").to_owned())
    };
    let cookie = login().await?;
    // Through the UI to the controller, then to the aggregator. No config is stored, so what
    // counts is that neither refuses the UI or is unreachable.
    let statuses = |cookie: String| {
        let (client, ui_url) = (&client, &ui_url);
        async move {
            let mut all = Vec::new();
            for path in ["/api/config", "/api/fleet/pools"] {
                let request = client.get(format!("{ui_url}{path}"));
                let response = request.header("cookie", &cookie).send().await?;
                all.push(response.status().as_u16());
            }
            anyhow::Ok(all)
        }
    };
    let before = statuses(cookie.clone()).await?;
    ensure!(
        !before.iter().any(|s| [401, 403, 502].contains(s)),
        "{before:?}"
    );
    let steady = |for_: Duration, cookie: String| {
        let (statuses, before) = (&statuses, &before);
        async move {
            let until = Instant::now() + for_;
            while Instant::now() < until {
                let now = statuses(cookie.clone()).await?;
                ensure!(now == *before, "{now:?}, before the change {before:?}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            anyhow::Ok(())
        }
    };
    let status = |url: &str, path: &str, bearer: String| {
        let request = client.get(format!("{url}{path}")).bearer_auth(bearer);
        async move { anyhow::Ok(request.send().await?.status().as_u16()) }
    };

    // The UI first, then the servers; and the other way round.
    for (generation, first, then) in [(2, clients, servers), (3, servers, clients)] {
        set(&first, generation);
        steady(STAGGER, cookie.clone()).await?;
        set(&then, generation);
        // Past every window: the old value is gone and the requests still pass.
        steady(Duration::from_secs(16), cookie.clone()).await?;
        for (url, path, role) in [
            (&controller_url, "/config/revisions", "admin"),
            (&aggregator_url, "/fleet/pools", "fleet"),
        ] {
            assert_eq!(status(url, path, value(role, generation - 1)).await?, 401);
            assert_eq!(status(url, path, value(role, generation)).await?, 200);
        }
    }

    // The UI restarted in the middle of a change starts with the new value.
    set(&servers, 4);
    set(&clients, 4);
    steady(STAGGER, cookie).await?;
    drop(ui);
    ui = program("wayhouse-ui", &ui_args)?;
    wait_http_up(&format!("{ui_url}/healthz"), STARTUP_TIMEOUT).await?;
    let cookie = login().await?;
    steady(STAGGER, cookie.clone()).await?;

    // A server restarted in the middle of one accepts only the new value, so the UI is refused
    // until it stops signing with the old one, and then recovers by itself.
    set(&servers, 5);
    set(&clients, 5);
    steady(STAGGER, cookie.clone()).await?;
    controller_proc.kill().await?;
    controller_proc = controller()?;
    wait_http_up(&format!("{controller_url}/healthz"), STARTUP_TIMEOUT).await?;
    wait_until(
        || async { Ok(statuses(cookie.clone()).await? == before) },
        Duration::from_secs(10),
        "the UI to reach the restarted controller",
    )
    .await?;
    steady(STAGGER, cookie).await?;
    drop((ui, controller_proc));
    Ok(())
}

#[tokio::test]
async fn an_ha_cluster_takes_new_tokens_node_by_node() -> Result<()> {
    build_fleet_bins()?;
    let client = wayhouse_http::client();
    let ports = (0..3).map(|_| free_port()).collect::<Result<Vec<_>>>()?;
    let peers = ports
        .iter()
        .enumerate()
        .map(|(i, p)| format!("{}=127.0.0.1:{p}", i + 1))
        .collect::<Vec<_>>()
        .join(",");
    let dirs = (0..3)
        .map(|_| tempfile::tempdir())
        .collect::<std::io::Result<Vec<_>>>()?;
    let write = |node: usize, generation| -> Result<()> {
        for role in ["auth", "ha"] {
            std::fs::write(
                dirs[node].path().join(format!("{role}-token")),
                value(role, generation),
            )?;
        }
        Ok(())
    };
    let start = |node: usize| {
        let file = |role: &str| {
            dirs[node]
                .path()
                .join(format!("{role}-token"))
                .display()
                .to_string()
        };
        let mut args = vec![
            "--ha-node-id".to_owned(),
            (node + 1).to_string(),
            "--ha-peers".to_owned(),
            peers.clone(),
            "--auth-token-file".to_owned(),
            file("auth"),
            "--ha-token-file".to_owned(),
            file("ha"),
        ];
        args.extend(other_roles());
        spawn_controller_env(
            dirs[node].path(),
            &format!("127.0.0.1:{}", ports[node]),
            &args,
            &[("WAYHOUSE_SECRET_REFRESH_SEC", REFRESH.to_owned())],
        )
    };
    let url = |node: usize| format!("http://127.0.0.1:{}", ports[node]);
    let mut procs = Vec::new();
    for node in 0..3 {
        write(node, 1)?;
        procs.push(start(node)?);
        wait_http_up(&format!("{}/healthz", url(node)), STARTUP_TIMEOUT).await?;
    }
    let config = minimal_wayhouse_config(free_port()?, free_port()?, free_port()?);
    // A write is replicated by the leader whichever node takes it, so it needs both tokens.
    let post = |node: usize, generation| {
        let request = client
            .post(format!("{}/config", url(node)))
            .bearer_auth(value("auth", generation))
            .body(config.clone());
        async move { anyhow::Ok(request.send().await?.status()) }
    };
    for node in 0..3 {
        wait_until(
            || async { Ok(post(node, 1).await?.is_success()) },
            STARTUP_TIMEOUT,
            "a leader",
        )
        .await?;
    }
    let all_accept = |generation, for_: Duration| {
        let post = &post;
        async move {
            let until = Instant::now() + for_;
            while Instant::now() < until {
                for node in 0..3 {
                    let status = post(node, generation).await?;
                    ensure!(status.is_success(), "node {}: {status}", node + 1);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            anyhow::Ok(())
        }
    };

    // The client keeps the old token until every node has the new one.
    for node in 0..3 {
        write(node, 2)?;
        all_accept(1, Duration::from_millis(1500)).await?;
    }
    // A node takes a new value after reading it twice, which can be later than the last stagger.
    for node in 0..3 {
        wait_until(
            || async { Ok(post(node, 2).await?.is_success()) },
            STARTUP_TIMEOUT,
            "every node to read the new value",
        )
        .await?;
    }
    // Then past every window.
    all_accept(2, Duration::from_secs(14)).await?;
    for node in 0..3 {
        assert_eq!(post(node, 1).await?.as_u16(), 401, "node {}", node + 1);
    }

    // After the windows a replica may be restarted: everyone signs with the new value.
    procs.remove(0).kill().await?;
    procs.push(start(0)?);
    wait_http_up(&format!("{}/healthz", url(0)), STARTUP_TIMEOUT).await?;
    wait_until(
        || async { Ok(post(0, 2).await?.is_success()) },
        STARTUP_TIMEOUT,
        "the restarted replica to take writes",
    )
    .await?;
    all_accept(2, Duration::from_secs(3)).await?;
    Ok(())
}
