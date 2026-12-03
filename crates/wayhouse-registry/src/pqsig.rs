//! Detached post-quantum signatures for registry artifacts and the release feed: ML-DSA-65
//! (FIPS 204) through aws-lc-rs. Replaces minisign (Ed25519), which is no longer trusted
//! (#853, #854).
//!
//! Three text formats, each one line or a few:
//!
//! * public key `wayhouse-pk1:ml-dsa-65:<base64 key>`
//! * secret key `wayhouse-sk1:ml-dsa-65:<base64 32-byte seed>` (the key pair is derived from the
//!   seed, so the secret stays small and a CI secret holds one line)
//! * signature, three lines: `wayhouse-sig1 ml-dsa-65 <key id>`, `claim: <claim>`, `<base64>`
//!
//! The signature covers the claim as well as the bytes, with a domain tag and the claim's
//! length in front, so a signature cannot be moved to another claim, another file or another
//! protocol. The claim is the same string the minisign trusted comment carried
//! (`wayhouse-v1 <kind> <name> <version> <abi> <sha256>`). The key id is the first 8 bytes
//! of the SHA-256 of the public key, for humans and for picking the right key; it is checked
//! but never trusted on its own.

use aws_lc_rs::signature::{
    KeyPair, PqdsaKeyPair, UnparsedPublicKey, ML_DSA_65, ML_DSA_65_SIGNING,
};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const PK_PREFIX: &str = "wayhouse-pk1:ml-dsa-65:";
const SK_PREFIX: &str = "wayhouse-sk1:ml-dsa-65:";
const SIG_HEADER: &str = "wayhouse-sig1 ml-dsa-65 ";
const DOMAIN: &[u8] = b"wayhouse-sig1\0";
const PK_LEN: usize = 1952;
const SIG_LEN: usize = 3309;
const SEED_LEN: usize = 32;

/// A public key that verifies signatures.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey {
    raw: Vec<u8>,
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PublicKey({})", self.key_id())
    }
}

impl PublicKey {
    /// Parses `wayhouse-pk1:ml-dsa-65:<base64>`. Anything else (a minisign key included) is
    /// refused.
    pub fn decode(text: &str) -> Result<Self, String> {
        let b64 = text
            .trim()
            .strip_prefix(PK_PREFIX)
            .ok_or("not a wayhouse ML-DSA-65 public key (expected `wayhouse-pk1:ml-dsa-65:...`)")?;
        let raw = B64
            .decode(b64)
            .map_err(|_| "the public key is not base64")?;
        if raw.len() != PK_LEN {
            return Err(format!(
                "an ML-DSA-65 public key is {PK_LEN} bytes, this one is {}",
                raw.len()
            ));
        }
        Ok(Self { raw })
    }

    pub fn encode(&self) -> String {
        format!("{PK_PREFIX}{}", B64.encode(&self.raw))
    }

    /// 16 hex characters: the start of the SHA-256 of the key.
    pub fn key_id(&self) -> String {
        Sha256::digest(&self.raw)[..8]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect()
    }

    /// Checks that `signature` (the three-line text) is this key's signature over `bytes` and
    /// that its signed claim is exactly `claim`.
    pub fn verify_claimed(
        &self,
        bytes: &[u8],
        signature: &[u8],
        claim: &str,
    ) -> Result<(), String> {
        let text = std::str::from_utf8(signature).map_err(|_| "signature is not UTF-8 text")?;
        let mut lines = text.lines();
        let header = lines.next().ok_or("signature is empty")?;
        let id = header
            .strip_prefix(SIG_HEADER)
            .ok_or("not a wayhouse ML-DSA-65 signature")?;
        let signed_claim = lines
            .next()
            .and_then(|l| l.strip_prefix("claim: "))
            .ok_or("signature has no claim line")?;
        let sig_b64 = lines.next().ok_or("signature has no signature line")?;
        if lines.next().is_some() {
            return Err("signature has trailing lines".into());
        }
        if id != self.key_id() {
            return Err(format!(
                "the signature is by key {id}, not by the pinned key {}",
                self.key_id()
            ));
        }
        let sig = B64
            .decode(sig_b64)
            .map_err(|_| "the signature is not base64")?;
        if sig.len() != SIG_LEN {
            return Err(format!("an ML-DSA-65 signature is {SIG_LEN} bytes"));
        }
        UnparsedPublicKey::new(&ML_DSA_65, &self.raw)
            .verify(&message(signed_claim, bytes), &sig)
            .map_err(|_| "the signature does not verify".to_string())?;
        if signed_claim != claim {
            return Err(format!(
                "the signature is for {signed_claim:?}, not for {claim:?}"
            ));
        }
        Ok(())
    }
}

/// The secret half. Held by the maintainer and the release workflows, never by the product.
pub struct SecretKey {
    seed: Zeroizing<[u8; SEED_LEN]>,
}

impl SecretKey {
    /// A fresh key from the system random source.
    pub fn generate() -> Result<Self, String> {
        let mut seed = Zeroizing::new([0u8; SEED_LEN]);
        aws_lc_rs::rand::fill(&mut seed[..]).map_err(|_| "no system randomness")?;
        Ok(Self { seed })
    }

    /// Parses `wayhouse-sk1:ml-dsa-65:<base64 seed>`.
    pub fn decode(text: &str) -> Result<Self, String> {
        let b64 = text
            .trim()
            .strip_prefix(SK_PREFIX)
            .ok_or("not a wayhouse ML-DSA-65 secret key")?;
        let raw = Zeroizing::new(
            B64.decode(b64)
                .map_err(|_| "the secret key is not base64")?,
        );
        let seed: [u8; SEED_LEN] = raw[..]
            .try_into()
            .map_err(|_| format!("the secret key seed is {SEED_LEN} bytes"))?;
        Ok(Self {
            seed: Zeroizing::new(seed),
        })
    }

    pub fn encode(&self) -> Zeroizing<String> {
        // Encoded straight into the zeroizing string: no intermediate copy of the seed text.
        let mut text = Zeroizing::new(String::from(SK_PREFIX));
        B64.encode_string(&self.seed[..], &mut text);
        text
    }

    fn pair(&self) -> PqdsaKeyPair {
        PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &self.seed[..])
            .expect("a 32-byte seed always makes an ML-DSA-65 key")
    }

    pub fn public_key(&self) -> PublicKey {
        PublicKey {
            raw: self.pair().public_key().as_ref().to_vec(),
        }
    }

    /// The three-line signature text for `bytes` under `claim` (one line, no newline).
    pub fn sign(&self, bytes: &[u8], claim: &str) -> Result<String, String> {
        if claim.contains(['\n', '\r']) {
            return Err("a claim is one line".into());
        }
        let pair = self.pair();
        let mut sig = vec![0u8; SIG_LEN];
        let n = pair
            .sign(&message(claim, bytes), &mut sig)
            .map_err(|_| "signing failed")?;
        sig.truncate(n);
        let id = self.public_key().key_id();
        Ok(format!(
            "{SIG_HEADER}{id}\nclaim: {claim}\n{}\n",
            B64.encode(sig)
        ))
    }
}

/// What is signed: domain tag, claim length, claim, then the bytes.
fn message(claim: &str, bytes: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(DOMAIN.len() + 8 + claim.len() + bytes.len());
    m.extend_from_slice(DOMAIN);
    m.extend_from_slice(&(claim.len() as u64).to_be_bytes());
    m.extend_from_slice(claim.as_bytes());
    m.extend_from_slice(bytes);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAIM: &str = "wayhouse-v1 plugin demo 1.0.0 1.0 abc";

    fn key() -> SecretKey {
        SecretKey::generate().unwrap()
    }

    #[test]
    fn a_signature_verifies_for_its_bytes_and_claim() {
        let k = key();
        let sig = k.sign(b"module bytes", CLAIM).unwrap();
        k.public_key()
            .verify_claimed(b"module bytes", sig.as_bytes(), CLAIM)
            .unwrap();
    }

    #[test]
    fn other_bytes_another_claim_or_another_key_are_refused() {
        let k = key();
        let sig = k.sign(b"module bytes", CLAIM).unwrap();
        let p = k.public_key();
        assert!(p
            .verify_claimed(b"module byteS", sig.as_bytes(), CLAIM)
            .is_err());
        let e = p
            .verify_claimed(
                b"module bytes",
                sig.as_bytes(),
                "wayhouse-v1 plugin demo 1.0.1 1.0 abc",
            )
            .unwrap_err();
        assert!(e.contains("is for"), "{e}");
        let e = key()
            .public_key()
            .verify_claimed(b"module bytes", sig.as_bytes(), CLAIM)
            .unwrap_err();
        assert!(e.contains("not by the pinned key"), "{e}");
    }

    #[test]
    fn the_claim_in_the_signature_text_cannot_be_edited() {
        let k = key();
        let sig = k.sign(b"x", CLAIM).unwrap();
        let edited = sig.replace("demo 1.0.0", "demo 9.9.9");
        let want = "wayhouse-v1 plugin demo 9.9.9 1.0 abc";
        assert_eq!(
            k.public_key().verify_claimed(b"x", edited.as_bytes(), want),
            Err("the signature does not verify".to_string())
        );
    }

    #[test]
    fn a_flipped_signature_byte_is_refused() {
        let k = key();
        let sig = k.sign(b"x", CLAIM).unwrap();
        let mut lines: Vec<String> = sig.lines().map(str::to_owned).collect();
        let mut raw = B64.decode(&lines[2]).unwrap();
        raw[100] ^= 1;
        lines[2] = B64.encode(raw);
        assert!(k
            .public_key()
            .verify_claimed(b"x", lines.join("\n").as_bytes(), CLAIM)
            .is_err());
    }

    #[test]
    fn malformed_signature_text_is_refused() {
        let k = key();
        let p = k.public_key();
        let good = k.sign(b"x", CLAIM).unwrap();
        for bad in [
            String::new(),
            "untrusted comment: minisign\nRWQ=\n".into(),
            format!("{good}extra\n"),
            good.replace("ml-dsa-65", "ml-dsa-44"),
            good.lines().take(2).collect::<Vec<_>>().join("\n"),
            good.replace("claim: ", "comment: "),
        ] {
            assert!(
                p.verify_claimed(b"x", bad.as_bytes(), CLAIM).is_err(),
                "{bad:?}"
            );
        }
        assert!(p.verify_claimed(b"x", &[0xff, 0xfe], CLAIM).is_err());
    }

    /// Callers cap the signature file they fetch (`MAX_SIGNATURE_BYTES` in wayhouse-ui); a real
    /// one with a long claim must stay well under it.
    #[test]
    fn a_real_signature_with_a_long_claim_is_about_five_kilobytes() {
        let claim = format!(
            "wayhouse-v1 plugin {} 10.20.30-rc.1 255.255 {}",
            "n".repeat(63),
            "f".repeat(64)
        );
        let sig = key().sign(b"x", &claim).unwrap();
        assert!((4500..6000).contains(&sig.len()), "{}", sig.len());
    }

    #[test]
    fn a_claim_with_a_newline_cannot_be_signed() {
        assert!(key().sign(b"x", "a\nb").is_err());
    }

    #[test]
    fn keys_round_trip_and_the_secret_is_its_seed() {
        let k = key();
        let again = SecretKey::decode(&k.encode()).unwrap();
        assert_eq!(k.public_key(), again.public_key());
        let p = PublicKey::decode(&k.public_key().encode()).unwrap();
        assert_eq!(p, k.public_key());
        assert_eq!(p.key_id().len(), 16);
        assert!(format!("{p:?}").contains(&p.key_id()));
    }

    #[test]
    fn minisign_keys_and_garbage_are_not_public_keys() {
        assert!(
            PublicKey::decode("RWRjcb9D6gMzQ9OZjXQAwiguEBMxBU2mn54kULUS+BPkny5+9laZNJqf").is_err()
        );
        assert!(PublicKey::decode("wayhouse-pk1:ml-dsa-65:AAAA").is_err());
        assert!(PublicKey::decode("wayhouse-pk1:ml-dsa-65:***").is_err());
        assert!(SecretKey::decode("wayhouse-sk1:ml-dsa-65:AAAA").is_err());
        assert!(SecretKey::decode("nope").is_err());
    }

    #[test]
    fn the_secret_key_text_is_not_in_debug_of_the_public_key() {
        let k = key();
        let sk = k.encode();
        assert!(!format!("{:?}", k.public_key()).contains(sk.as_str()));
    }
}
