//! The public key the maintainer signs the release feed with (`release-feed.json` on each
//! GitHub release). A separate key from the sniffer and plugin registry key: that one signs
//! code that runs inside the proxy, this one only a list of version numbers.
//!
//! Only the public half lives here. The private half is the `RELEASE_SIGNING_KEY` secret of
//! the release workflow.
//!
//! The Ed25519 minisign key (id `433303EA43BF7163`) that used to be pinned here is retired
//! (#853): Ed25519 is no longer trusted. This ML-DSA-65 key (`wayhouse-registry-gen keygen`)
//! replaces it; feeds signed with the old key no longer verify.

/// `wayhouse-pk1:ml-dsa-65:...` public key.
pub const RELEASE_FEED_PUBKEY: Option<&str> =
    Some("wayhouse-pk1:ml-dsa-65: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");

/// The backup key: the next key, pinned ahead of time so that a release signed with it
/// verifies on installs that already carry this build. `None` until the maintainer generates
/// one (`wayhouse-registry-gen keygen`) and pins it here. An empty slot trusts nothing.
pub const RELEASE_FEED_BACKUP_PUBKEY: Option<&str> = None;

/// The keys a feed signature may verify against: the active key, then the backup if one is
/// pinned. A feed verifies against any one of them.
#[must_use]
pub fn release_feed_keys() -> Vec<&'static str> {
    pinned(RELEASE_FEED_PUBKEY, RELEASE_FEED_BACKUP_PUBKEY)
}

fn pinned<'a>(active: Option<&'a str>, backup: Option<&'a str>) -> Vec<&'a str> {
    active.into_iter().chain(backup).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_slot_adds_no_key() {
        assert_eq!(pinned(Some("a"), None), vec!["a"]);
        assert_eq!(pinned(Some("a"), Some("b")), vec!["a", "b"]);
        assert!(pinned(None, None).is_empty());
    }

    #[test]
    fn every_pinned_key_parses() {
        for k in release_feed_keys() {
            assert!(crate::pqsig::PublicKey::decode(k).is_ok(), "{k}");
        }
    }
}
