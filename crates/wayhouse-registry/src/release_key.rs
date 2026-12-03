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
    Some("wayhouse-pk1:ml-dsa-65:uvYclCJGmU0fEUsUknolaCkNUTRVSw+zOQfNnYCwFe0AsyzPhHs2EjBalhiCtgBTvg9baVS7yP/hnUBFza+UbskX9UPbcbblAPmk3305ggPwR9+szC1JdqGBqF930b0ZUigPy/WX4K+P31CpWhdCswNuLvt2qosxjOuZxAWwGkaU3EgCiNqkx2d+llYBAeLDpWF+5s8VaePTUI8bYjYyVbl+NDN018RO323B4q3byNR2lPvQxUcMj/h1LZQIYcl1bMLvu/T68u4Hu8+Nc5RdKBLWUYw3ZqLPWEZ6MTmkKkwxehX/0Uun4vqv+0KBUhQIHv1Rggkz1kdBtpNLHGgYfoZe0VgOlZenUV9EPnYbGXc6EWhbCbWpk6yjLyrv9R2moZNz4O5oDW/jpJeeNEz+0yt3bAAB5mpnTMKXf+gOojfjFUdJZeQKP/2igu1W+RglgmjKlPPG/LHiEVYhbQU3BiJYd1Oht14Ja8BL9fbaQMJnwGuYQr+TKWmecR4MxAI0bnR3dy5/fFeXB2pVQyxyIOIYElksxAb+VNC33U+uyvKfsvTNgRhMF6sK2+4RqgPitu8iaeX5/ZRL45WOYPCnVJeo2U7c/swCOR+khfBbGoPwy5+76XWaU5fdOewN6ecis8ULQBNOVAsbRLZjuPlLPklnl42lPzNGcWIJ1Lv4sIRwW33kU1EdJfse7J/z5R2Bns+TRs10kzV7hxCCDmMEay0DVtmspQDdQhqnCWTba/AB6Jt16B3ccL9X9CF9K9gQImVRo7bsn87M0FgJZ3/nvuzh2+Z+kHDaBqPhjUyx46mvWvUtoCnYppPbP+xI6c3BVITCqyWKIoRAMegHghudYJe8E1oOeJhYd6vOgGrUMVnqzcCRqFQLbuDQ68Tfmx50mh6zGzOhZs2ZIoOVc5FNg0j50TsCJB8D4M9vHMZ8LDes7TGCrei+T4pj3Cvc8mI5+o8DlSVJR7vkCy3SEAUnHtvzCpxW4irQiCb/FPSuX3BD9qTkNxsh1j4alFrA2dv8Kxe1YmXI0aE+X/N0fcO+HDQg9WftHkbiBhoVN+ZwVCUdRcZfoTSapxyA4B6t3k65s+BwRncU9ZXziEsywKPKW7t0Nzbb/qFIdmlgwnEJviaxV84cJXr7FVukznhTz1TaFzZjMCtKxT2PobLT5SXSL3UFLwo0O5KCdpQ2Bm/97C8jbpnl5XUG0iidBlNyLXdaUacPQUSgFvCE9PqCEmuRuU0PpQkvsraqcv6k/Dr7MDhbSQtm6JrmkFNgptm1nMacVV8A+mn2hve6KB/EqhDJ81Bs8smFldHhf9ZC+qzIKXfGEOkCruY3CZm6s5G/fE0WIWJATG5UdhdGSVKn6AL8Uwf94WyZqCPKXke9Em0MQUN9/ICDkbx+s883sTkVdfkBNVbeCp6SNGI9WJvT2cL5gTsPKsQQwuPgaBcs5R/7mxB82C1NzQZSD5dajeXCCn1QqrdlqOUjvG48rvQ4hEaYZ7mCg3m2NSjmWQKfCcXmSmpb1v/h3TibpzO07ysjP1e2c8jRJM23vO44zs01q+ToKAwQzU81Epcm3tqX8mwTCZJGZfbuvZaV1de66+pSesuz6Pl8xOpfJsseG/k4Ehb83v3YXJE1QhWGF1ULzzzbCFuX9DtwU/x0jK+266riOVy46eGh6Hpafw9DhwoHR4126HrVxPh/OT1G4Ld7sjtn1MgfJZiqdJHMRdRR3bEJiGNcd22AxZ0dl/1JTzsqYFKxRCCIHdS4t5O+3ElDkNNinRtvMFV2nc3vgL2BAqTlQ0GQSyKhQJurya661WBFZss11MV0DMjms6MUNDSg+IXouV/Mb00gkzWP0sgfmBdzs8SvWInncA3YrPpEb5HuJIsdtEmFZV0Nd+GTiihkZmdip88URCG55Jz5uzK2KDoZ2RrcHJIqSLZ4/N/0VxVrZb3wXssB/2WBCZ6XKjFSShIekOyi4atz3gmz9F3x0xDGNl5nFiD6mej4MyVi4BXjYYILb/1kK/JeJioqjaLFmvbvWHFGFzl3nkCZfRmos79puYu59hwt4+74V92E4ft9xugQg859keojIBm/sx2jrUzJzYEBGDYh0F62bK6BntS/om1D+pEMjhF+Ex7VAvGUmLlCnRj3PDXvoQ4Kz7WVdw54LcUgxe/Opu474N9XEkJXiM9ymyOs+ZtBYEIwjGBvbJzyra2DPGWJORs4FWK7Han4FxmKi/Qaywaf2hzfEJDZbab3KYDcdt2do4NKWR3ThOai9jD+5Vh7sWVSjC4SjOENKguN3dK1tJk15OXzfege8E1D1Roc0JZsLSzgtLhxvbwSecUEHjGOONNBtkmZYNQlektCs+SQVoW0S+uY7oLwz3ZtKkbgT+O7Iy7hy/bXlxKhk80hJGcjCpj3ilu11TNFEHPjyoZ7HpnFoo3BlUjUC2ZV3tt0iZeLd/K96qgjBNZtKYzsG/BH+xmkXs31czDDXi8aaI+4kZ9DerpasZw4WJZFLV0bLbKI0bSnaxBt0mdksj1ArPHU7q4tj6aFQm1+GRCKsrJlF6EbTdSr3mNEpR3Q+8f4eDw+RTF4cKmAGT9GwK3BGglv2jatcElrNXkkDzg=");

/// The backup key: the next key, pinned ahead of time so that a release signed with it
/// verifies on installs that already carry this build. `None` until the maintainer generates
/// one (`wayhouse-registry-gen keygen`) and pins it here. An empty slot trusts nothing.
pub const RELEASE_FEED_BACKUP_PUBKEY: Option<&str> =
    Some("wayhouse-pk1:ml-dsa-65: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");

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
