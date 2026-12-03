//! The public key the official sniffer and plugin registries sign with (one key for both,
//! decision 2A of wave 3).
//!
//! The maintainer generated the key pair offline; only the public half lives here. A
//! version that lists a signature in the official registry is verified against it, and a
//! signature that does not verify is an error, never a quiet downgrade. A version without a
//! signature still installs, shown as unsigned (sniffers: as before; plugins: after an
//! explicit confirm).

/// `wayhouse-pk1:ml-dsa-65:...` ML-DSA-65 public key, generated with
/// `wayhouse-registry-gen keygen`. The Ed25519 minisign key (id `C44491B8C8BF6083`) that was
/// pinned before is retired (#853): versions signed with it no longer verify and must be
/// re-published.
pub const OFFICIAL_PUBKEY: Option<&str> =
    Some("wayhouse-pk1:ml-dsa-65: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");

/// The backup key: the next key, pinned ahead of time so that artifacts signed with it
/// verify on installs that already carry this build. `None` until the maintainer generates one
/// (`wayhouse-registry-gen keygen`) and pins it here. An empty slot trusts nothing.
pub const OFFICIAL_BACKUP_PUBKEY: Option<&str> = None;

/// The pinned official keys: the active key, then the backup if one is pinned. A signature
/// verifies against any one of them; none pinned means nothing verifies.
pub fn official_keys() -> Vec<wayhouse_registry::pqsig::PublicKey> {
    parsed(OFFICIAL_PUBKEY, OFFICIAL_BACKUP_PUBKEY)
}

fn parsed(active: Option<&str>, backup: Option<&str>) -> Vec<wayhouse_registry::pqsig::PublicKey> {
    active
        .into_iter()
        .chain(backup)
        .filter_map(|k| match wayhouse_registry::pqsig::PublicKey::decode(k) {
            Ok(key) => Some(key),
            // Never silent: a key that does not parse trusts nothing, so say so. The test
            // `every_pinned_official_key_parses` keeps a bad constant from being committed.
            Err(why) => {
                tracing::error!(%why, "a pinned official registry key does not parse and is ignored");
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use wayhouse_registry::pqsig::SecretKey;

    /// A pinned key must parse; an unparsable one would silently make everything unsigned.
    #[test]
    fn every_pinned_official_key_parses() {
        for k in [super::OFFICIAL_PUBKEY, super::OFFICIAL_BACKUP_PUBKEY]
            .into_iter()
            .flatten()
        {
            assert!(
                wayhouse_registry::pqsig::PublicKey::decode(k).is_ok(),
                "{k}"
            );
        }
    }

    #[test]
    fn an_empty_slot_adds_no_key() {
        let a = SecretKey::generate().unwrap().public_key().encode();
        let b = SecretKey::generate().unwrap().public_key().encode();
        assert!(super::parsed(None, None).is_empty());
        assert_eq!(super::parsed(Some(&a), None).len(), 1);
        assert_eq!(super::parsed(Some(&a), Some(&b)).len(), 2);
        // A backup alone still counts, and a garbled one is dropped, never trusted.
        assert_eq!(super::parsed(None, Some(&b)).len(), 1);
        assert!(super::parsed(None, Some("wayhouse-pk1:ml-dsa-65:AAAA")).is_empty());
    }
}
