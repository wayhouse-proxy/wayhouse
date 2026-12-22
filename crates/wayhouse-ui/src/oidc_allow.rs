//! The optional allow-file of the SSO login (`--oidc-allow-file`, #910, design D6B).
//!
//! Without it, anyone the identity provider vouches for who is in a mapped group gets in. With it,
//! the user must **also** be listed, so offboarding a person is one line here even when the
//! provider's groups lag. The file only ever narrows: the group map stays the source of the role,
//! and an entry's `role` can only lower it.
//!
//! ```yaml
//! users:
//!   - { iss: https://auth.example.com/realms/ops, sub: 7f3c2a, role: viewer }
//!   - { email: ops@example.com }   # only matches when the token says email_verified
//! ```
//! `iss` + `sub` is the safe key (an email can be reassigned or unverified); both must be given.

use std::path::Path;

use serde::Deserialize;

use crate::role::Role;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    users: Vec<Entry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    iss: Option<String>,
    sub: Option<String>,
    email: Option<String>,
    role: Option<String>,
}

/// A parsed, validated allow-list.
#[derive(Debug, Default)]
pub struct AllowList {
    entries: Vec<(Key, Option<Role>)>,
}

#[derive(Debug)]
enum Key {
    Subject { iss: String, sub: String },
    Email(String),
}

impl AllowList {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("--oidc-allow-file {}: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| anyhow::anyhow!("--oidc-allow-file {}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let file: File = serde_norway::from_str(text)?;
        let mut entries = Vec::with_capacity(file.users.len());
        for (i, e) in file.users.into_iter().enumerate() {
            let at = i + 1;
            let key = match (e.iss, e.sub, e.email) {
                (Some(iss), Some(sub), None) if !iss.is_empty() && !sub.is_empty() => {
                    Key::Subject { iss, sub }
                }
                (None, None, Some(email)) if !email.is_empty() => Key::Email(email),
                _ => anyhow::bail!("entry {at} needs either iss and sub, or email, not a mix"),
            };
            let role = match e.role.as_deref() {
                None => None,
                Some("viewer") => Some(Role::Viewer),
                Some("operator") => Some(Role::Operator),
                Some("admin") => Some(Role::Admin),
                Some(other) => anyhow::bail!("entry {at}: unknown role {other:?}"),
            };
            entries.push((key, role));
        }
        Ok(AllowList { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The role `mapped` becomes for this user, or `None` when the user is not listed. An email
    /// entry counts only when the (verified) token says `email_verified: true`.
    pub fn admit(
        &self,
        issuer: &str,
        subject: &str,
        email: Option<&str>,
        email_verified: bool,
        mapped: Role,
    ) -> Option<Role> {
        // Every matching entry counts and the lowest outcome wins, so a second entry for the same
        // person can never undo a restriction.
        self.entries
            .iter()
            .filter(|(key, _)| match key {
                Key::Subject { iss, sub } => iss == issuer && sub == subject,
                Key::Email(want) => {
                    email_verified && email.is_some_and(|e| e.eq_ignore_ascii_case(want))
                }
            })
            .map(|(_, cap)| cap.map_or(mapped, |c| c.min(mapped)))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISS: &str = "https://auth.example.com";

    fn list(yaml: &str) -> AllowList {
        AllowList::parse(yaml).unwrap()
    }

    #[test]
    fn a_listed_subject_is_admitted_and_others_are_not() {
        let l = list("users:\n  - {iss: https://auth.example.com, sub: u1}\n");
        assert_eq!(
            l.admit(ISS, "u1", None, false, Role::Admin),
            Some(Role::Admin)
        );
        assert_eq!(l.admit(ISS, "u2", None, false, Role::Admin), None);
        assert_eq!(
            l.admit("https://evil.example", "u1", None, false, Role::Admin),
            None
        );
    }

    #[test]
    fn the_entry_role_can_only_lower_the_mapped_role() {
        let l = list("users:\n  - {iss: https://auth.example.com, sub: u1, role: viewer}\n  - {iss: https://auth.example.com, sub: u2, role: admin}\n");
        assert_eq!(
            l.admit(ISS, "u1", None, false, Role::Admin),
            Some(Role::Viewer)
        );
        assert_eq!(
            l.admit(ISS, "u2", None, false, Role::Viewer),
            Some(Role::Viewer),
            "never raises"
        );
    }

    #[test]
    fn an_email_entry_needs_a_verified_address_and_ignores_case() {
        let l = list("users:\n  - {email: Ops@Example.com}\n");
        assert!(l
            .admit(ISS, "x", Some("ops@example.com"), true, Role::Operator)
            .is_some());
        assert!(l
            .admit(ISS, "x", Some("ops@example.com"), false, Role::Operator)
            .is_none());
        assert!(l
            .admit(ISS, "x", Some("other@example.com"), true, Role::Operator)
            .is_none());
        assert!(l.admit(ISS, "x", None, true, Role::Operator).is_none());
    }

    #[test]
    fn several_matching_entries_give_the_lowest_role() {
        let l = list("users:\n  - {iss: https://auth.example.com, sub: u1, role: viewer}\n  - {iss: https://auth.example.com, sub: u1}\n  - {email: a@example.com}\n");
        assert_eq!(
            l.admit(ISS, "u1", None, false, Role::Admin),
            Some(Role::Viewer)
        );
        assert_eq!(
            l.admit(ISS, "u1", Some("A@Example.com"), true, Role::Operator),
            Some(Role::Viewer)
        );
    }

    #[test]
    fn malformed_files_are_refused() {
        for bad in [
            "users:\n  - {sub: u1}\n",
            "users:\n  - {iss: https://a, sub: u1, email: a@b}\n",
            "users:\n  - {email: a@b, role: root}\n",
            "users:\n  - {email: a@b, extra: 1}\n",
            "users:\n  - {iss: '', sub: ''}\n",
            "nope: []\n",
            "",
        ] {
            assert!(AllowList::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_empty_list_admits_nobody() {
        let l = list("users: []\n");
        assert!(l.is_empty());
        assert!(l.admit(ISS, "u1", None, false, Role::Admin).is_none());
    }
}
