//! The public key the maintainer signs the release feed with (`release-feed.json` on each
//! GitHub release). A separate key from the sniffer and plugin registry key: that one signs
//! code that runs inside the proxy, this one only a list of version numbers.
//!
//! Only the public half lives here. The private half is the `RELEASE_SIGNING_KEY` secret of
//! the release workflow.
//!
//! The Ed25519 minisign key (id `433303EA43BF7163`) that used to be pinned here is retired
//! (#853): Ed25519 is no longer trusted. Until the maintainer generates the ML-DSA key
//! (`wayhouse-registry-gen keygen`) and pins it here, no release feed verifies and the
//! update check says so; nothing is trusted by default.

/// `wayhouse-pk1:ml-dsa-65:...`, or `None` until the key is generated and pinned.
pub const RELEASE_FEED_PUBKEY: Option<&str> = None;
