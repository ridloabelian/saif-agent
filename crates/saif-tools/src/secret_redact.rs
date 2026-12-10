use regex::{Captures, Regex};
use std::sync::OnceLock;

fn ecosystem_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b(?:fr_(?:live|test)_[A-Za-z0-9_-]{6,}|GOCSPX-[A-Za-z0-9_-]{10,}|ya29\.[A-Za-z0-9._-]{10,})",
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

fn google_refresh_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^|[^A-Za-z0-9+/])(1//0[A-Za-z0-9_-]{10,})").unwrap_or_else(|_| unreachable!())
    })
}

fn ani_env_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?m)\b(ANI_(?:SEK_PREVIOUS_KEY|SEK_KEY|PAYMENKU_API_KEY|PAYMENKU_SECRET|WA_TOKEN))([ \t]*[:=][ \t]*)("[^"\n\\]*"|'[^'\n\\]*'|"[^"\n]*$|'[^'\n]*$|[^\s"'\\,;)}\]]+)"#,
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

/// Redact core `saif-config` patterns plus FlareRoute, Google OAuth, and ANI secrets.
pub fn redact_ecosystem_secrets(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let step1 = saif_config::redact_sensitive_text(input);
    let step2 = ecosystem_token_re().replace_all(&step1, "[REDACTED_API_KEY]");
    let step3 = google_refresh_re().replace_all(&step2, "${1}[REDACTED_API_KEY]");
    ani_env_secret_re()
        .replace_all(&step3, |caps: &Captures| {
            let value = &caps[3];
            if value.starts_with("[REDACTED")
                || value.starts_with("\"[REDACTED")
                || value.starts_with("'[REDACTED")
            {
                return caps[0].to_string();
            }
            format!("{}{}[REDACTED_SECRET]", &caps[1], &caps[2])
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_flareroute_google_oauth_and_ani_secrets() {
        let fr_live = format!("fr_{}_{}", "live", "synthetic987654");
        let fr_test = format!("fr_{}_{}", "test", "synthetic123456");
        let g_secret = format!("{}-{}", "GOCSPX", "AbCdEf1234567890");
        let g_access = format!("{}.{}", "ya29", "a0ARrdaM_synthToken_999");
        let g_refresh = format!("{}//0{}", "1", "9AbCdEfGhIjKlMnOp");
        let ani_line = format!(
            "{}=rot_k1 {}=prev_k0 {}=pmk_123 {}=pmk_sec {}=wa_tok_999",
            "ANI_SEK_KEY",
            "ANI_SEK_PREVIOUS_KEY",
            "ANI_PAYMENKU_API_KEY",
            "ANI_PAYMENKU_SECRET",
            "ANI_WA_TOKEN"
        );

        let raw = format!(
            "keys {fr_live} and {fr_test} | oauth {g_secret} {g_access} TOKEN={g_refresh} | {ani_line}"
        );
        let redacted = redact_ecosystem_secrets(&raw);

        for secret in [&fr_live, &fr_test, &g_secret, &g_access, &g_refresh] {
            assert!(!redacted.contains(secret), "leaked token: {secret}");
        }
        for literal in ["rot_k1", "prev_k0", "pmk_123", "pmk_sec", "wa_tok_999"] {
            assert!(!redacted.contains(literal), "leaked ANI secret: {literal}");
        }
        assert!(redacted.contains("[REDACTED_API_KEY]"));
        assert!(redacted.contains("ANI_SEK_KEY=[REDACTED_SECRET]"));
        assert!(redacted.contains("ANI_SEK_PREVIOUS_KEY=[REDACTED_SECRET]"));
        assert!(redacted.contains("ANI_PAYMENKU_API_KEY=[REDACTED_SECRET]"));
        assert!(redacted.contains("ANI_PAYMENKU_SECRET=[REDACTED_SECRET]"));
        assert!(redacted.contains("ANI_WA_TOKEN=[REDACTED_SECRET]"));

        // Safe idempotency and JSON preservation check.
        assert_eq!(redact_ecosystem_secrets(&redacted), redacted);
        let serialized = serde_json::json!({
            "msg": format!("{}={}", "ANI_SEK_KEY", "synth_json_val"),
            "ok": true
        })
        .to_string();
        let redacted_json = redact_ecosystem_secrets(&serialized);
        let parsed: serde_json::Value = serde_json::from_str(&redacted_json).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["msg"], "ANI_SEK_KEY=[REDACTED_SECRET]");
    }
}
