//! Format checks for Teams IDs that arrive from outside, such as in change
//! notifications (M3). Anything that fails these is dropped.

/// Chat IDs look like `19:{guid}_{guid}@unq.gbl.spaces`,
/// `19:{hex}@thread.v2`, `19:meeting_{base64}@thread.v2` or `48:notes`.
pub fn is_chat_id(s: &str) -> bool {
    let Some((prefix, rest)) = s.split_once(':') else {
        return false;
    };
    (1..=4).contains(&prefix.len())
        && prefix.bytes().all(|b| b.is_ascii_digit())
        && !rest.is_empty()
        && s.len() <= 256
        && rest.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@' | b':' | b'=')
        })
}

/// Message IDs are the creation time in epoch milliseconds, as a string.
pub fn is_message_id(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_chat_ids() {
        assert!(is_chat_id(
            "19:8b081ef6-4792-4def-b2c9-c363a1bf41d5_5031bb31-22c0-4f6f-9f73-91d34ab2b32d@unq.gbl.spaces"
        ));
        assert!(is_chat_id("19:561082c0f3f847a58069deb8eb300807@thread.v2"));
        assert!(is_chat_id(
            "19:meeting_MjdhNjM4YzUtYzExZi00OTFkLTkzZTAtNTVlNmZmMDhkNGU2@thread.v2"
        ));
        assert!(is_chat_id("48:notes"));
    }

    #[test]
    fn hostile_chat_ids() {
        for bad in [
            "",
            "19:",
            ":abc",
            "abc",
            "19:abc/../../me",
            "19:abc?x=1",
            "19:abc#frag",
            "19:a b",
            "19:abc%2F",
            "x9:abc",
            "12345:abc",
        ] {
            assert!(!is_chat_id(bad), "{bad:?}");
        }
        assert!(!is_chat_id(&format!("19:{}", "a".repeat(300))));
    }

    #[test]
    fn message_ids() {
        assert!(is_message_id("1616990032035"));
        assert!(!is_message_id(""));
        assert!(!is_message_id("16169900320x5"));
        assert!(!is_message_id("1".repeat(21).as_str()));
    }
}
