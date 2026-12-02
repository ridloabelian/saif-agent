use axum::http::StatusCode;
use sha2::{Digest, Sha256};

/// Constant-time byte slice comparison (length mismatch still walks the longer operand).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max = a.len().max(b.len());
    for i in 0..max {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// Pure-Rust RFC 2104 HMAC-SHA256 using `sha2::Sha256` with a 64-byte block size.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut padded_key = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        padded_key[..32].copy_from_slice(&digest);
    } else {
        padded_key[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= padded_key[i];
        opad[i] ^= padded_key[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Verify Meta WhatsApp Cloud `X-Hub-Signature-256: sha256=<hex>` webhook signature.
pub fn verify_whatsapp_signature(app_secret: &str, raw_body: &[u8], header_val: &str) -> bool {
    if app_secret.is_empty() {
        return false;
    }
    let trimmed = header_val.trim();
    let Some(hex_sig) = trimmed.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(provided) = hex::decode(hex_sig) else {
        return false;
    };
    if provided.len() != 32 {
        return false;
    }
    let expected = hmac_sha256(app_secret.as_bytes(), raw_body);
    constant_time_eq(&provided, &expected)
}

/// Verify Meta WhatsApp Cloud webhook subscription challenge (`GET /webhooks/{platform}`).
pub fn verify_webhook_challenge(
    mode: Option<&str>,
    token: Option<&str>,
    challenge: Option<&str>,
    expected_token: &str,
) -> Result<String, StatusCode> {
    if expected_token.is_empty() || mode != Some("subscribe") {
        return Err(StatusCode::FORBIDDEN);
    }
    let Some(got_token) = token else {
        return Err(StatusCode::FORBIDDEN);
    };
    if !constant_time_eq(got_token.as_bytes(), expected_token.as_bytes()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let Some(ch) = challenge.filter(|c| !c.is_empty()) else {
        return Err(StatusCode::FORBIDDEN);
    };
    Ok(ch.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4231_test_vector_1_matches_hmac_sha256() {
        // RFC 4231 Test Case 1: Key = 0x0b * 20, Data = "Hi There"
        let key = [0x0bu8; 20];
        let mac = hmac_sha256(&key, b"Hi There");
        assert_eq!(
            hex::encode(mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn rfc4231_test_vector_6_long_key_hashes_before_padding() {
        // RFC 4231 Test Case 6: Key = 0xaa * 131 (> 64 bytes)
        let key = [0xaau8; 131];
        let data = b"Test Using Larger Than Block-Size Key - Hash Key First";
        let mac = hmac_sha256(&key, data);
        assert_eq!(
            hex::encode(mac),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn verify_whatsapp_signature_enforces_exact_hmac_and_prefix() {
        let secret = "app-secret-xyz";
        let body = br#"{"object":"whatsapp_business_account"}"#;
        let mac = hex::encode(hmac_sha256(secret.as_bytes(), body));
        let header = format!("sha256={mac}");

        assert!(verify_whatsapp_signature(secret, body, &header));
        assert!(verify_whatsapp_signature(
            secret,
            body,
            &format!("sha256={}", mac.to_ascii_uppercase())
        ));
        assert!(!verify_whatsapp_signature(secret, b"tampered", &header));
        assert!(!verify_whatsapp_signature("wrong-secret", body, &header));
        assert!(!verify_whatsapp_signature("", body, &header));
        assert!(!verify_whatsapp_signature(secret, body, &mac));
        assert!(!verify_whatsapp_signature(secret, body, "sha256=not-hex"));
        assert!(!verify_whatsapp_signature(secret, body, "sha256=deadbeef"));
    }

    #[test]
    fn verify_webhook_challenge_validates_mode_token_and_challenge() {
        assert_eq!(
            verify_webhook_challenge(
                Some("subscribe"),
                Some("verify-tok"),
                Some("123456"),
                "verify-tok"
            ),
            Ok("123456".to_string())
        );
        assert_eq!(
            verify_webhook_challenge(
                Some("unsubscribe"),
                Some("verify-tok"),
                Some("1"),
                "verify-tok"
            ),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            verify_webhook_challenge(Some("subscribe"), Some("wrong"), Some("1"), "verify-tok"),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            verify_webhook_challenge(Some("subscribe"), Some("verify-tok"), None, "verify-tok"),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            verify_webhook_challenge(Some("subscribe"), Some(""), Some("1"), ""),
            Err(StatusCode::FORBIDDEN)
        );
    }
}
