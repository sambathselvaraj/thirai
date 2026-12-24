use rand::RngCore;
use subtle::ConstantTimeEq;

/// Generates a 128-bit random URL-safe hex token (32 characters).
pub fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Generates a 4-digit numeric PIN for web receiver authorization.
pub fn generate_pin() -> String {
    let mut bytes = [0u8; 4];
    rand::rng().fill_bytes(&mut bytes);
    let num = u32::from_le_bytes(bytes) % 10_000;
    format!("{num:04}")
}

/// Constant-time string comparison for session tokens and PINs.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Redacts 32-char hex tokens in URLs or strings for safe `info`-level logging.
pub fn redact_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 32 <= bytes.len()
            && bytes[i..i + 32].iter().all(|b| b.is_ascii_hexdigit())
            && (i == 0 || !bytes[i - 1].is_ascii_hexdigit())
            && (i + 32 == bytes.len() || !bytes[i + 32].is_ascii_hexdigit())
        {
            out.push_str("<redacted-token>");
            i += 32;
        } else {
            // Preserve valid UTF-8 by advancing char-by-char from `input[i..]`.
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn tokens_are_128bit_hex_and_unique() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(constant_time_eq(&a, &a));
        assert!(!constant_time_eq(&a, &b));
    }

    #[test]
    fn redact_masks_url_tokens() {
        let tok = "0123456789abcdef0123456789abcdef";
        let url = format!("http://192.168.1.10:8080/s/{tok}/live.m3u8");
        assert_eq!(
            redact_tokens(&url),
            "http://192.168.1.10:8080/s/<redacted-token>/live.m3u8"
        );
    }

    proptest! {
        #[test]
        fn constant_time_eq_matches_std(a in ".*", b in ".*") {
            prop_assert_eq!(constant_time_eq(&a, &b), a == b);
        }
    }
}
