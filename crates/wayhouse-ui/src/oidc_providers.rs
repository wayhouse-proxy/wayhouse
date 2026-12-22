//! `--oidc-providers-file`: several identity providers, each with its own button, client, role
//! map and (optionally) allow-file (#923, D7B).
//!
//! ```yaml
//! providers:
//!   - name: corp                      # a-z, 0-9, '-': part of the URL and of the audit name
//!     issuer: https://auth.example.com/realms/ops
//!     client_id: wayhouse-ui
//!     client_secret_file: /run/secrets/corp-oidc   # omit for a public (PKCE-only) client
//!     role_map: [admin=wayhouse-admins, viewer=wayhouse-viewers]
//!     scopes: [profile, email, groups]            # optional, default profile + email
//!     groups_claim: groups                         # optional
//!     display_claim: preferred_username            # optional
//!     allow_file: /etc/wayhouse/corp-allow.yaml    # optional
//! ```
//!
//! Everything shared (the public URL, the cookie key, the session lifetime, clock skew) stays a
//! command-line flag. A secret is only ever read from its file, never written in this one.

use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    providers: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub name: String,
    pub issuer: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret_file: Option<PathBuf>,
    pub role_map: Vec<String>,
    #[serde(default = "default_scopes")]
    pub scopes: Vec<String>,
    #[serde(default = "default_groups")]
    pub groups_claim: String,
    #[serde(default = "default_display")]
    pub display_claim: String,
    #[serde(default)]
    pub allow_file: Option<PathBuf>,
}

fn default_scopes() -> Vec<String> {
    vec!["profile".into(), "email".into()]
}
fn default_groups() -> String {
    "groups".into()
}
fn default_display() -> String {
    "preferred_username".into()
}

/// The providers in `path`: at least one, each with a plain unique name.
pub fn load(path: &Path) -> anyhow::Result<Vec<Entry>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("--oidc-providers-file {}: {e}", path.display()))?;
    parse(&text).map_err(|e| anyhow::anyhow!("--oidc-providers-file {}: {e}", path.display()))
}

pub fn parse(text: &str) -> anyhow::Result<Vec<Entry>> {
    let file: File = serde_norway::from_str(text)?;
    anyhow::ensure!(!file.providers.is_empty(), "no providers listed");
    let mut seen = std::collections::HashSet::new();
    for p in &file.providers {
        anyhow::ensure!(
            crate::oidc::valid_provider_name(&p.name),
            "provider name {:?} must be 1-32 characters of a-z, 0-9 and '-', not starting with '-'",
            p.name
        );
        anyhow::ensure!(
            seen.insert(p.name.clone()),
            "provider {:?} is listed twice",
            p.name
        );
    }
    Ok(file.providers)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = "providers:\n  - {name: corp, issuer: 'https://a.example', client_id: c, role_map: ['admin=g']}\n  - {name: partner, issuer: 'https://b.example', client_id: d, role_map: ['viewer=h'], groups_claim: roles}\n";

    #[test]
    fn a_list_parses_with_defaults() {
        let p = parse(OK).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].groups_claim, "groups");
        assert_eq!(p[1].groups_claim, "roles");
        assert_eq!(p[0].scopes, ["profile", "email"]);
    }

    #[test]
    fn bad_lists_are_refused() {
        for bad in [
            "providers: []",
            "providers:\n  - {name: Corp, issuer: x, client_id: c, role_map: []}",
            "providers:\n  - {name: a/b, issuer: x, client_id: c, role_map: []}",
            &format!("{OK}  - {{name: corp, issuer: 'https://c.example', client_id: e, role_map: ['admin=g']}}\n"),
            "providers:\n  - {name: a, issuer: x, client_id: c, role_map: [], client_secret: inline}",
            "other: 1",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
