//! The public key the official sniffer and plugin registries sign with (one key for both,
//! decision 2A of wave 3).
//!
//! The maintainer generated the key pair offline; only the public half lives here. A
//! version that lists a signature in the official registry is verified against it, and a
//! signature that does not verify is an error, never a quiet downgrade. A version without a
//! signature still installs, shown as unsigned (sniffers: as before; plugins: after an
//! explicit confirm).

/// `wayhouse-pk1:ml-dsa-65:...` public key, or `None` until the maintainer generates the
/// ML-DSA key (`wayhouse-registry-gen keygen`) and pins it here. The Ed25519 minisign key
/// (id `C44491B8C8BF6083`) that was pinned before is retired (#853): until the new key is
/// pinned nothing in the official registries counts as signed, so a plugin install asks the
/// operator to confirm, as for an unsigned one.
pub const OFFICIAL_PUBKEY: Option<&str> = None;

/// The parsed official key, if one is configured and valid.
pub fn official_key() -> Option<wayhouse_registry::pqsig::PublicKey> {
    OFFICIAL_PUBKEY.and_then(|k| wayhouse_registry::pqsig::PublicKey::decode(k).ok())
}

#[cfg(test)]
mod tests {
    /// A pinned key must parse; an unparsable one would silently make everything unsigned.
    #[test]
    fn a_pinned_official_key_parses() {
        if let Some(k) = super::OFFICIAL_PUBKEY {
            assert!(wayhouse_registry::pqsig::PublicKey::decode(k).is_ok());
            assert!(super::official_key().is_some());
        } else {
            assert!(super::official_key().is_none());
        }
    }
}
