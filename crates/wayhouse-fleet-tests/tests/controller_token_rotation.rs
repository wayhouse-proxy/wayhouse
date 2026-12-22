//! `wayhouse-controller` follows its token files: a new value works without a restart, and the
//! old one stops working once its window has passed.

use std::time::Duration;

use anyhow::Result;
use wayhouse_fleet_tests::{
    build_fleet_bins, free_port, spawn_controller_env, wait_http_up, wait_until, STARTUP_TIMEOUT,
};

/// A value no two roles or generations share.
fn value(role: &str, generation: u8) -> String {
    format!("{role}-{generation}-0123456789abcdef")
}

/// How often a change to the token `name` was refused, from the metrics text.
fn refusals(metrics: &str, name: &str) -> u64 {
    let series = format!("wayhouse_secret_refresh_failures_total{{name=\"{name}\"");
    metrics
        .lines()
        .find(|l| l.starts_with(&series))
        .and_then(|l| l.rsplit(' ').next()?.parse().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn rotated_admin_and_scoped_tokens_take_over() -> Result<()> {
    build_fleet_bins()?;
    let dir = tempfile::tempdir()?;
    let roles = ["auth", "proxy", "agent", "metrics"];
    let file = |role: &str| dir.path().join(role);
    let mut args = Vec::new();
    for role in roles {
        std::fs::write(file(role), value(role, 1))?;
        args.push(format!("--{role}-token-file"));
        args.push(file(role).display().to_string());
    }
    let data = dir.path().join("data");
    std::fs::create_dir(&data)?;
    let port = free_port()?;
    let url = format!("http://127.0.0.1:{port}");
    let _controller = spawn_controller_env(
        &data,
        &format!("127.0.0.1:{port}"),
        &args,
        &[("WAYHOUSE_SECRET_REFRESH_SEC", "1".to_string())],
    )?;
    wait_http_up(&format!("{url}/healthz"), STARTUP_TIMEOUT).await?;

    let client = wayhouse_http::client();
    let status = |path: &str, bearer: String| {
        let request = client.get(format!("{url}{path}")).bearer_auth(bearer);
        async move { anyhow::Ok(request.send().await?.status().as_u16()) }
    };
    // Admin only, on the proxy's list, and behind its own token.
    let routes = [
        ("auth", "/config/revisions"),
        ("proxy", "/features/overrides"),
        ("metrics", "/metrics"),
    ];
    for (role, path) in routes {
        assert_eq!(status(path, value(role, 1)).await?, 200, "{role}");
        assert_eq!(status(path, value(role, 2)).await?, 401, "{role}");
    }
    for role in roles {
        std::fs::write(file(role), value(role, 2))?;
    }
    for (role, path) in routes {
        wait_until(
            || async { Ok(status(path, value(role, 2)).await? == 200) },
            Duration::from_secs(30),
            role,
        )
        .await?;
        assert_eq!(status(path, value(role, 1)).await?, 200, "old {role}");
    }
    for (role, path) in routes {
        wait_until(
            || async { Ok(status(path, value(role, 1)).await? == 401) },
            Duration::from_secs(30),
            role,
        )
        .await?;
        assert_eq!(status(path, value(role, 2)).await?, 200, "new {role}");
    }
    // The agent may not be given the admin token: the change is refused for as long as it is
    // there, past the window that would have ended the old agent token.
    std::fs::write(file("agent"), value("auth", 2))?;
    wait_until(
        || async {
            let request = client.get(format!("{url}/metrics"));
            let text = request.bearer_auth(value("metrics", 2)).send().await?;
            Ok(refusals(&text.text().await?, "agent-token") >= 12)
        },
        Duration::from_secs(60),
        "the refused agent token to be counted",
    )
    .await?;
    let agent_route = "/proxy-peers/subscribe";
    assert_eq!(status(agent_route, value("agent", 2)).await?, 200);
    // A scoped token still reaches only its own list.
    assert_eq!(status("/config/revisions", value("proxy", 2)).await?, 401);
    Ok(())
}
