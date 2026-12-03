//! The OpenAPI description of the controller's HTTP API.
//!
//! Each module that serves routes describes them with `#[utoipa::path]` on its handlers and a
//! small `…Doc` type that lists them; [`openapi`] merges those into one document.
//! `docs/reference/openapi/controller.json` is the checked-in rendering the docs site is built
//! from, and the test `the_checked_in_spec_is_current` fails when it is stale.
//! `the_spec_matches_the_routes_in_the_sources` fails when a route is served without a
//! description or the other way round.

use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme};
use utoipa::{Modify, OpenApi};

/// The JSON error shape every route of this API uses.
#[derive(serde::Serialize, utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the handlers build `{"error": ...}` inline
pub(crate) struct ErrorBody {
    /// What went wrong, in one sentence.
    #[schema(example = "no revision 99")]
    pub error: String,
}

/// The head of the document: title, description and the bearer scheme.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "wayhouse controller API",
        description = "The HTTP API of `wayhouse-controller` (default `:9901`): config revisions, enrollment, \
        plugins, secrets, certificates, feature overrides, the HA cluster and the console's records.",
        license(name = "MIT OR Apache-2.0"),
    ),
    components(schemas(ErrorBody)),
    modifiers(&BearerAuth),
)]
struct ControllerApi;

/// Adds the bearer scheme.
struct BearerAuth;

impl Modify for BearerAuth {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "`Authorization: Bearer <token>`. The admin token (`--auth-token`) works on every route; \
                         the proxy, agent, UI and origin tokens work on the routes each operation lists. \
                         With no `--auth-token` the API is open.",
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

/// Records on each operation which scoped tokens may call it (`x-wayhouse-tokens`), from the same
/// tables the server enforces.
fn note_scoped_tokens(openapi: &mut utoipa::openapi::OpenApi) {
    use utoipa::openapi::path::{Operation, PathItem};
    type Pick = fn(&mut PathItem) -> Option<&mut Operation>;
    let methods: [(axum::http::Method, Pick); 5] = [
        (axum::http::Method::GET, |i| i.get.as_mut()),
        (axum::http::Method::POST, |i| i.post.as_mut()),
        (axum::http::Method::PUT, |i| i.put.as_mut()),
        (axum::http::Method::PATCH, |i| i.patch.as_mut()),
        (axum::http::Method::DELETE, |i| i.delete.as_mut()),
    ];
    for (path, item) in &mut openapi.paths.paths {
        for (method, pick) in &methods {
            let Some(op) = pick(item) else { continue };
            let tokens = crate::scoped_auth::accepted_by(method, path);
            op.extensions = Some(
                utoipa::openapi::extensions::Extensions::builder()
                    .add("x-wayhouse-tokens", serde_json::json!(tokens))
                    .build(),
            );
        }
    }
}

/// The merged document.
pub fn openapi() -> utoipa::openapi::OpenApi {
    let mut doc = ControllerApi::openapi();
    doc.merge(crate::serve::ServiceDoc::openapi());
    doc.merge(crate::api::ConfigDoc::openapi());
    doc.merge(crate::enroll::EnrollDoc::openapi());
    doc.merge(crate::ha::members::MembersDoc::openapi());
    doc.merge(crate::adopt::AdoptDoc::openapi());
    doc.merge(crate::addresses::api::AddressesDoc::openapi());
    doc.merge(crate::intent::api::IntentApiDoc::openapi());
    doc.merge(crate::registry::RegistriesDoc::openapi());
    doc.merge(crate::origin::PskDoc::openapi());
    doc.merge(crate::plugins::api::PluginsDoc::openapi());
    doc.merge(crate::plugins::routes::PluginRoutesDoc::openapi());
    doc.merge(crate::plugins::hooks::HooksDoc::openapi());
    doc.merge(crate::plugins::declared::PlanDoc::openapi());
    doc.merge(crate::ui_data::api::UiDataDoc::openapi());
    doc.merge(crate::acme::api::AcmeDoc::openapi());
    doc.merge(crate::acme::bundles::BundlesDoc::openapi());
    doc.merge(crate::acme::challenge::ChallengeDoc::openapi());
    note_scoped_tokens(&mut doc);
    doc
}

/// The document as JSON.
pub fn openapi_json() -> serde_json::Value {
    serde_json::to_value(openapi()).expect("the spec serializes")
}

#[cfg(test)]
mod tests {
    /// `docs/reference/openapi/controller.json` is the rendering the docs site is built from.
    /// Regenerate it with `WAYHOUSE_UPDATE_OPENAPI=1 cargo test -p wayhouse-controller openapi`.
    #[test]
    fn the_checked_in_spec_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/reference/openapi/controller.json");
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
            "{} is out of date; run `WAYHOUSE_UPDATE_OPENAPI=1 cargo test -p wayhouse-controller openapi` and commit it",
            path.display()
        );
    }

    /// The exact paths the source scan below cannot pair up, each with the reason. A path is
    /// listed whole, never by prefix, so a literal route added next to one of them is still checked.
    const OUTSIDE_THE_SCAN: &[&str] = &[
        // The Raft replicas' own calls: in the sources, not part of the public API.
        "/raft/append",
        "/raft/plugin-blob/{sha256}",
        "/raft/plugin-hook/{id}",
        "/raft/plugin-secret",
        "/raft/pre-ha",
        "/raft/snapshot",
        "/raft/vote",
        "/raft/whoami",
        // Registered from a base path or a loop at run time (`format!("{base}/{{name}}")`), so no
        // `.route("...")` literal exists to find. `peers/api.rs`, `registry.rs`, `ui_data/api.rs`.
        "/peers",
        "/peers/subscribe",
        "/peers/{name}",
        "/proxy-peers",
        "/proxy-peers/subscribe",
        "/proxy-peers/{name}",
        "/ui/dashboards",
        "/ui/dashboards/{name}",
        "/ui/defaults",
        "/ui/filters",
        "/ui/filters/{name}",
        "/ui/layout",
        "/ui/node-tags",
        "/ui/node-tags/{name}",
        "/ui/themes",
        "/ui/themes/{name}",
        // Served by `wayhouse_http::metrics::router`.
        "/metrics",
    ];

    fn outside_the_scan(path: &str) -> bool {
        OUTSIDE_THE_SCAN.contains(&path)
    }

    /// The text of the balanced `(...)` group that opens at `open`.
    fn group(src: &str, open: usize) -> &str {
        let mut depth = 0usize;
        for (i, c) in src[open..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return &src[open..open + i + 1];
                    }
                }
                _ => {}
            }
        }
        panic!("unbalanced parentheses after a `.route(`");
    }

    /// Every `(METHOD, path)` the sources register with a literal `.route("path", get(..).post(..))`.
    fn routes_in_the_sources() -> std::collections::BTreeSet<(String, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let mut found = std::collections::BTreeSet::new();
        for file in files {
            let src = std::fs::read_to_string(&file).unwrap();
            // Leave out the test module, whose throwaway routers are not the API.
            let code = src.split("\n#[cfg(test)]\nmod ").next().unwrap();
            for (at, _) in code.match_indices(".route(") {
                let call = group(code, at + ".route".len());
                let Some(rest) = call.strip_prefix('(').map(str::trim_start) else {
                    continue;
                };
                // A path that is not a literal is listed in `OUTSIDE_THE_SCAN`.
                let Some(rest) = rest.strip_prefix('"') else {
                    continue;
                };
                // `{*suffix}` and `{suffix}` are the same parameter to the spec.
                let path = rest[..rest.find('"').unwrap()].replace("{*", "{");
                for method in ["get", "post", "put", "patch", "delete"] {
                    let has = call.match_indices(&format!("{method}(")).any(|(i, _)| {
                        !call[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_')
                    });
                    if has {
                        found.insert((method.to_uppercase(), path.clone()));
                    }
                }
            }
        }
        found
    }

    /// The router and the description agree: every route the sources register is described, and
    /// every described route is registered. A route that cannot be found by reading the sources is
    /// listed in `OUTSIDE_THE_SCAN`.
    ///
    /// The scan reads `.route("literal", get(..).post(..))` calls outside `#[cfg(test)] mod`s; a
    /// route registered any other way must be listed there or it fails this test.
    #[test]
    fn the_spec_matches_the_routes_in_the_sources() {
        let served = routes_in_the_sources();
        let doc = super::openapi_json();
        let mut described = std::collections::BTreeSet::new();
        for (path, item) in doc["paths"].as_object().unwrap() {
            for method in item.as_object().unwrap().keys() {
                described.insert((method.to_uppercase(), path.clone()));
            }
        }
        for (method, path) in &served {
            assert!(
                outside_the_scan(path) || described.contains(&(method.clone(), path.clone())),
                "{method} {path} is served but the spec does not describe it"
            );
        }
        for (method, path) in &described {
            assert!(
                outside_the_scan(path) || served.contains(&(method.clone(), path.clone())),
                "{method} {path} is described but no `.route(\"{path}\", ..)` serves it"
            );
        }
    }
}
