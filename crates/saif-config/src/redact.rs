use regex::{Captures, Regex};
use std::sync::OnceLock;

fn bearer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(authorization\s*:\s*bearer\s+|\bbearer\s+)([A-Za-z0-9._~+/=-]{12,})")
            .unwrap_or_else(|_| unreachable!())
    })
}

fn connstr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b((?:postgres|postgresql|mysql|redis|rediss|mongodb|mongodb\+srv|amqp|amqps)://[^/\s:@]*:)([^@\s/]+)(@)",
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

fn api_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:sk-ant-[A-Za-z0-9_-]{10,}|sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[0-9A-Za-z_-]{20,}|\b[MN][A-Za-z0-9_-]{23,}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,}\b|\b\d{8,12}:AA[A-Za-z0-9_-]{30,}\b)",
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

/// CLI credential flags (`--api-key sk-...`, `--token=abc`, `-k secret`), including
/// truncated/unclosed quoted values at end-of-line.
fn cli_flag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?m)(^|[\s=(,\[])(--access-token|--auth-token|--api-key|--password|--secret|--token|--pass|-k)(=|[ \t]+)("[^"\n]*"|'[^'\n]*'|"[^"\n]*$|'[^'\n]*$|[^\s"'`\-,;)\]][^\s"'`,;)\]]*)"#,
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

fn url_query_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)([?&](?:api_?key|access_?token|auth_?token|token|secret|password|passwd)=)([^&\s#"']+)"#,
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

fn bare_kv_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?m)(^|[\s(,\[{;])((?i:api_?key|access_?token|auth_?token|client_?secret|secret_?key|private_?key|password|passwd))([ \t]*[:=][ \t]*)("[^"\n]*"|'[^'\n]*'|"[^"\n]*$|'[^'\n]*$|[^\s,;'"`)\]}]+)"#,
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

/// Structured secret redaction matching Hermes `agent/redact_*.py` boundaries:
/// masks Bearer headers, database connection string credentials, API/bot token shapes,
/// URL query parameters, CLI credential flags, and bare key-value secret assignments.
pub fn redact_sensitive_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let step1 = bearer_re().replace_all(input, "${1}[REDACTED_SECRET]");
    let step2 = connstr_re().replace_all(&step1, "${1}[REDACTED_DB_SECRET]${3}");
    let step3 = api_key_re().replace_all(&step2, "[REDACTED_API_KEY]");
    let step4 = url_query_secret_re().replace_all(&step3, |caps: &Captures| {
        if caps[2].starts_with("[REDACTED") {
            caps[0].to_string()
        } else {
            format!("{}[REDACTED_SECRET]", &caps[1])
        }
    });
    let step5 = cli_flag_re().replace_all(&step4, |caps: &Captures| {
        let value = &caps[4];
        if value.starts_with("[REDACTED") {
            return caps[0].to_string();
        }
        format!("{}{}{}[REDACTED_SECRET]", &caps[1], &caps[2], &caps[3])
    });
    bare_kv_secret_re()
        .replace_all(&step5, |caps: &Captures| {
            let value = &caps[4];
            if value.starts_with("[REDACTED")
                || value.starts_with("\"[REDACTED")
                || value.starts_with("'[REDACTED")
            {
                return caps[0].to_string();
            }
            format!("{}{}{}[REDACTED_SECRET]", &caps[1], &caps[2], &caps[3])
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_cli_credential_flags() {
        assert_eq!(
            redact_sensitive_text("mytool --token abc123secret --verbose"),
            "mytool --token [REDACTED_SECRET] --verbose"
        );
        assert_eq!(
            redact_sensitive_text("mytool --api-key=xyz789"),
            "mytool --api-key=[REDACTED_SECRET]"
        );
        assert_eq!(
            redact_sensitive_text("--password hunter2"),
            "--password [REDACTED_SECRET]"
        );
        assert_eq!(
            redact_sensitive_text("login --pass p4ss --access-token t0k --auth-token a7h"),
            "login --pass [REDACTED_SECRET] --access-token [REDACTED_SECRET] --auth-token [REDACTED_SECRET]"
        );
        assert_eq!(
            redact_sensitive_text("run(--secret=s3cr3t, -k mykey)"),
            "run(--secret=[REDACTED_SECRET], -k [REDACTED_SECRET])"
        );
        assert_eq!(
            redact_sensitive_text("args=[--token,\"quoted value\"] x --token \"two words\""),
            "args=[--token,\"quoted value\"] x --token [REDACTED_SECRET]"
        );
        assert_eq!(
            redact_sensitive_text("FLAGS=--token=abc"),
            "FLAGS=--token=[REDACTED_SECRET]"
        );
    }

    #[test]
    fn prose_and_identifier_hyphens_are_untouched() {
        let prose = "this is a non-token value and a pre-password-check step";
        assert_eq!(redact_sensitive_text(prose), prose);
        let ident = "call my-token helper and x--token y";
        assert_eq!(redact_sensitive_text(ident), ident);
        let dangling = "pass --token";
        assert_eq!(redact_sensitive_text(dangling), dangling);
        let next_flag = "cmd --token --verbose";
        assert_eq!(redact_sensitive_text(next_flag), next_flag);
        let longer_flag = "cmd --tokens 5 --passphrase-file f";
        assert_eq!(redact_sensitive_text(longer_flag), longer_flag);
    }

    #[test]
    fn quoted_dict_keys_are_untouched() {
        let json = r#"{"--token": "abc", '--api-key': 'xyz'}"#;
        assert_eq!(redact_sensitive_text(json), json);
    }

    #[test]
    fn existing_passes_still_apply_and_compose() {
        assert_eq!(
            redact_sensitive_text("Authorization: Bearer sk-live-secret-token-123456"),
            "Authorization: Bearer [REDACTED_SECRET]"
        );
        assert_eq!(
            redact_sensitive_text("cli --api-key sk-abcdefghijklmnopqrstuv"),
            "cli --api-key [REDACTED_API_KEY]"
        );
        assert_eq!(
            redact_sensitive_text("Normal status message without secrets (port 8787)."),
            "Normal status message without secrets (port 8787)."
        );
    }

    #[test]
    fn redacts_url_query_truncated_cli_quotes_and_bare_kv_assignments() {
        assert_eq!(
            redact_sensitive_text("https://api.example/v1?api_key=supersecret123&ok=1"),
            "https://api.example/v1?api_key=[REDACTED_SECRET]&ok=1"
        );
        assert_eq!(
            redact_sensitive_text("https://mcp.example/sse?token=tok999#frag"),
            "https://mcp.example/sse?token=[REDACTED_SECRET]#frag"
        );
        assert_eq!(
            redact_sensitive_text(r#"mytool --token "trunc_secret_no_end"#),
            "mytool --token [REDACTED_SECRET]"
        );
        assert_eq!(
            redact_sensitive_text("password=hunter2_secret"),
            "password=[REDACTED_SECRET]"
        );
        assert_eq!(
            redact_sensitive_text("cfg={api_key: 'my_secret_val', ok: 1}"),
            "cfg={api_key: [REDACTED_SECRET], ok: 1}"
        );
    }
}
