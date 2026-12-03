//! The OpenAPI description of the aggregator's HTTP API.
//!
//! Each module that serves routes describes them with `#[utoipa::path]` on its handlers and a
//! small `…Doc` type that lists them; [`openapi`] merges those into one document.
//! `docs/reference/openapi/aggregator.json` is the checked-in rendering the docs site is built
//! from, and the test `the_checked_in_spec_is_current` fails when it is stale.
//! `the_spec_matches_the_router` fails when a route is served without a description or the
//! other way round.

use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme};
use utoipa::{Modify, OpenApi};

/// The JSON error shape the aggregator's routes use.
#[derive(serde::Serialize, utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the handlers build `{"error": ...}` inline
pub(crate) struct ErrorBody {
    /// What went wrong, in one sentence.
    #[schema(example = "range must be 5m, 15m or 1h")]
    pub error: String,
}

/// The head of the document: title, description and the bearer schemes.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "wayhouse aggregator API",
        description = "The HTTP API of `wayhouse-aggregator` (default `:9902`): the push endpoint the proxies report to, \
        the fleet read views, and the verbs that fan out to every instance's own admin API.",
        license(name = "MIT OR Apache-2.0"),
    ),
    components(schemas(ErrorBody)),
    modifiers(&Schemes),
)]
struct AggregatorApi;

/// Adds the bearer schemes.
struct Schemes;

impl Modify for Schemes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "`Authorization: Bearer <token>` with the token of `--auth-token`. With no `--auth-token` the \
                         API is open, which is only accepted on a loopback listener. A missing or wrong token is \
                         answered `401`.",
                    ))
                    .build(),
            ),
        );
        components.add_security_scheme(
            "ingest",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "`Authorization: Bearer <token>` with the token of `--ingest-token`. It is a different secret \
                         from `--auth-token`, so the proxies that push telemetry cannot read or drive the fleet.",
                    ))
                    .build(),
            ),
        );
        openapi.security = Some(vec![SecurityRequirement::new(
            "bearer",
            Vec::<String>::new(),
        )]);
    }
}

/// The whole document.
pub fn openapi() -> utoipa::openapi::OpenApi {
    let mut doc = AggregatorApi::openapi();
    doc.merge(crate::api::ApiDoc::openapi());
    doc.merge(crate::fanout::FanoutDoc::openapi());
    doc.merge(crate::serve::ServiceDoc::openapi());
    doc
}

/// The document as JSON.
pub fn openapi_json() -> serde_json::Value {
    serde_json::to_value(openapi()).expect("the spec serializes")
}

#[cfg(test)]
mod tests {
    /// `docs/reference/openapi/aggregator.json` is the rendering the docs site is built from.
    /// Regenerate it with `WAYHOUSE_UPDATE_OPENAPI=1 cargo test -p wayhouse-aggregator openapi`.
    #[test]
    fn the_checked_in_spec_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/reference/openapi/aggregator.json");
        let mut want = serde_json::to_string_pretty(&super::openapi_json()).unwrap();
        want.push('\n');
        if std::env::var_os("WAYHOUSE_UPDATE_OPENAPI").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &want).unwrap();
            return;
        }
        let have = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            have == want,
            "{} is out of date; run `WAYHOUSE_UPDATE_OPENAPI=1 cargo test -p wayhouse-aggregator openapi` and commit it",
            path.display()
        );
    }

    /// The router and the description agree: every described route exists, and no route exists
    /// that is not described.
    #[tokio::test]
    async fn the_spec_matches_the_router() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        let store = std::sync::Arc::new(crate::ingest::IngestStore::new());
        let app = crate::api::router(crate::api::AppState::new(store));
        let send = |method: &str, path: String| {
            let app = app.clone();
            let method: Method = method.parse().unwrap();
            async move {
                let req = Request::builder()
                    .method(method)
                    .uri(path)
                    // `/ingest` is behind the protocol gate, which answers before the router
                    // can tell a missing method from a present one.
                    .header(
                        wayhouse_http::protocol::HEADER,
                        wayhouse_http::protocol::ProtocolVersion::CURRENT.to_string(),
                    )
                    .body(Body::empty())
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                // Read a body only for a 404: `/fleet/subscribe` streams and never ends.
                let empty = status == StatusCode::NOT_FOUND
                    && axum::body::to_bytes(resp.into_body(), 1 << 20)
                        .await
                        .unwrap()
                        .is_empty();
                // An unmatched route answers 404 with no body; a handler's own 404 carries one.
                status == StatusCode::METHOD_NOT_ALLOWED || empty
            }
        };
        let fill = |path: &str| {
            let mut out = String::new();
            let mut in_param = false;
            for c in path.chars() {
                match c {
                    '{' => {
                        in_param = true;
                        out.push('x');
                    }
                    '}' => in_param = false,
                    _ if !in_param => out.push(c),
                    _ => {}
                }
            }
            out
        };

        let doc = super::openapi_json();
        let mut described = std::collections::BTreeSet::new();
        for (path, item) in doc["paths"].as_object().unwrap() {
            for method in item.as_object().unwrap().keys() {
                described.insert((method.to_uppercase(), path.clone()));
            }
        }
        for (method, path) in &described {
            // Served by `serve.rs`, outside `api::router`.
            if path == "/healthz" || path == "/metrics" {
                continue;
            }
            assert!(
                !send(method, fill(path)).await,
                "{method} {path} is described but the router has no such route"
            );
        }
        // The other direction: no method on a described path is served without being described.
        let paths: std::collections::BTreeSet<&String> = described.iter().map(|(_, p)| p).collect();
        for path in paths {
            if path == "/healthz" || path == "/metrics" {
                continue;
            }
            for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
                if !send(method, fill(path)).await {
                    assert!(
                        described.contains(&(method.to_string(), path.clone())),
                        "{method} {path} is served but not described"
                    );
                }
            }
        }
        // And no route path in the sources is left out of the description.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(dir).unwrap() {
            let file = entry.unwrap().path();
            if file.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let src = std::fs::read_to_string(&file).unwrap();
            let code = src.split("\n#[cfg(test)]\nmod ").next().unwrap();
            for part in code.split(".route(").skip(1) {
                let Some(rest) = part.trim_start().strip_prefix('"') else {
                    continue;
                };
                let path = &rest[..rest.find('"').unwrap()];
                assert!(
                    doc["paths"].get(path).is_some(),
                    "{} serves {path}, which the spec does not describe",
                    file.display()
                );
            }
        }
    }
}
