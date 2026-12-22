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
    // A scoped token still reaches only its own list.
    assert_eq!(status("/config/revisions", value("proxy", 2)).await?, 401);
    Ok(())
}
