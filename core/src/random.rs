use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// `nbytes` random bytes from the OS, as unpadded base64url. Used for PKCE
/// verifiers, OAuth `state`, and (in M3) the webhook path and `clientState`.
pub(crate) fn token(nbytes: usize) -> String {
    let mut buf = vec![0u8; nbytes];
    getrandom::fill(&mut buf).expect("the OS random number generator failed");
    URL_SAFE_NO_PAD.encode(buf)
}

/// A random float in `[0, 1)` for backoff jitter.
pub(crate) fn unit_f64() -> f64 {
    let bits = getrandom::u64().unwrap_or(u64::MAX / 2);
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_length_and_alphabet() {
        let t = super::token(32);
        assert_eq!(t.len(), 43);
        assert!(
            t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_ne!(t, super::token(32));
    }

    #[test]
    fn unit_range() {
        for _ in 0..1000 {
            let x = super::unit_f64();
            assert!((0.0..1.0).contains(&x));
        }
    }
}
