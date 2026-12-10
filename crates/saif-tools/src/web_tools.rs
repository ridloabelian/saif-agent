use crate::registry::{ToolContext, ToolError};
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::OnceLock;
use std::time::Duration;

fn html_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<script[^>]*>.*?</script>|<style[^>]*>.*?</style>|<[^>]+>")
            .expect("valid static html regex")
    })
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        || o[0] >= 240
}

fn rfc6052_ipv4(raw: u128, prefix_len: u8) -> Ipv4Addr {
    if prefix_len == 96 {
        return Ipv4Addr::from((raw & 0xFFFF_FFFF) as u32);
    }
    let without_u_octet = ((raw >> 64) << 56) | (raw & ((1u128 << 56) - 1));
    Ipv4Addr::from(((without_u_octet >> (88 - prefix_len)) & 0xFFFF_FFFF) as u32)
}

/// Extract embedded IPv4 addresses carried inside IPv6 transition/tunneling wrappers
/// (`utils/url_safety.py`: IPv4-mapped, IPv4-translated, NAT64 well-known/local-use,
/// IPv4-compatible, 6to4, and Teredo).
fn embedded_ipv4_readings(v6: Ipv6Addr) -> (Option<Ipv4Addr>, Vec<Ipv4Addr>) {
    let segs = v6.segments();
    let raw = u128::from(v6);

    if let Some(mapped) = v6.to_ipv4_mapped() {
        return (Some(mapped), vec![mapped]);
    }
    // IPv4-translated `::ffff:0:0/96`
    if segs[0..6] == [0, 0, 0, 0, 0xffff, 0] {
        let v4 = rfc6052_ipv4(raw, 96);
        return (Some(v4), vec![v4]);
    }
    // RFC 6052 NAT64 well-known prefix `64:ff9b::/96`
    if segs[0..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        let v4 = rfc6052_ipv4(raw, 96);
        return (Some(v4), vec![v4]);
    }

    let mut readings = Vec::new();
    // 6to4 `2002::/16`
    if segs[0] == 0x2002 {
        readings.push(Ipv4Addr::from(((segs[1] as u32) << 16) | (segs[2] as u32)));
    }
    // Teredo `2001:0000::/32` (server IPv4 + obfuscated client IPv4)
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        readings.push(Ipv4Addr::from(((segs[2] as u32) << 16) | (segs[3] as u32)));
        readings.push(Ipv4Addr::from(
            (((segs[6] as u32) << 16) | (segs[7] as u32)) ^ 0xFFFF_FFFF,
        ));
    }
    // IPv4-compatible `::/96`
    if segs[0..6] == [0, 0, 0, 0, 0, 0] {
        readings.push(rfc6052_ipv4(raw, 96));
    }
    // RFC 8215 NAT64 local-use `64:ff9b:1::/48` across all valid RFC 6052 prefix lengths
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001 {
        for plen in [48u8, 56, 64, 96] {
            readings.push(rfc6052_ipv4(raw, plen));
        }
    }
    (None, readings)
}

fn is_special_use_ipv6(v6: Ipv6Addr) -> bool {
    let segs = v6.segments();
    // Discard-only `100::/64`
    (segs[0..4] == [0x0100, 0, 0, 0])
        // Benchmarking `2001:2::/48`
        || (segs[0..3] == [0x2001, 0x0002, 0])
        // ORCHIDv2 `2001:20::/28`
        || (segs[0] == 0x2001 && (segs[1] & 0xfff0) == 0x0020)
        // Deprecated site-local `fec0::/10`
        || ((segs[0] & 0xffc0) == 0xfec0)
        // NAT64 local-use `64:ff9b:1::/48`, IPv4-compatible `::/96`, 6to4 `2002::/16`, Teredo `2001::/32`
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001)
        || (segs[0..6] == [0, 0, 0, 0, 0, 0])
        || (segs[0] == 0x2002)
        || (segs[0] == 0x2001 && segs[1] == 0)
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => {
            let (direct_v4, floor_readings) = embedded_ipv4_readings(v6);
            if let Some(v4) = direct_v4 {
                return is_forbidden_ipv4(v4);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || is_special_use_ipv6(v6)
                || floor_readings.into_iter().any(is_forbidden_ipv4)
        }
    }
}

pub fn validate_public_url(raw_url: &str, allow_private: bool) -> Result<reqwest::Url, ToolError> {
    let trimmed = raw_url.trim();
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ToolError::InvalidArgs(
            "URL contains invalid control characters".to_string(),
        ));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|e| ToolError::InvalidArgs(format!("invalid URL '{raw_url}': {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ToolError::InvalidArgs(format!(
            "unsupported URL scheme '{}': only http/https allowed",
            url.scheme()
        )));
    }
    if allow_private {
        return Ok(url);
    }
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::InvalidArgs("URL missing host".to_string()))?;
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".local") {
        return Err(ToolError::Execution(format!(
            "SSRF guard blocked private/local host '{host}'"
        )));
    }
    // Use the parsed host: `host_str()` keeps the `[...]` brackets of IPv6 literals, which
    // `IpAddr::from_str` rejects, so bracketed literals would otherwise skip the IP check.
    let literal_ip = match url.host() {
        Some(url::Host::Ipv4(v4)) => Some(IpAddr::V4(v4)),
        Some(url::Host::Ipv6(v6)) => Some(IpAddr::V6(v6)),
        _ => None,
    };
    if let Some(ip) = literal_ip {
        if is_forbidden_ip(ip) {
            return Err(ToolError::Execution(format!(
                "SSRF guard blocked non-public IP '{ip}'"
            )));
        }
    } else if let Ok(addrs) = (host, url.port_or_known_default().unwrap_or(80)).to_socket_addrs() {
        for addr in addrs {
            if is_forbidden_ip(addr.ip()) {
                return Err(ToolError::Execution(format!(
                    "SSRF guard blocked host '{host}' resolving to non-public IP {}",
                    addr.ip()
                )));
            }
        }
    }
    Ok(url)
}

/// Validate a redirect target on every hop against SSRF rules and cross-origin credential leaks.
pub fn validate_redirect_target(
    next_url: &reqwest::Url,
    previous_url: &reqwest::Url,
    allow_private: bool,
) -> Result<(), String> {
    let same_origin = (
        next_url.scheme(),
        next_url.host_str(),
        next_url.port_or_known_default(),
    ) == (
        previous_url.scheme(),
        previous_url.host_str(),
        previous_url.port_or_known_default(),
    );
    if !same_origin && (!next_url.username().is_empty() || next_url.password().is_some()) {
        return Err("SSRF guard blocked credential-bearing cross-origin redirect".to_string());
    }
    validate_public_url(next_url.as_str(), allow_private).map_err(|e| e.to_string())?;
    Ok(())
}

/// Build a reqwest redirect policy that re-validates every redirect hop against SSRF guards.
pub fn build_ssrf_safe_redirect_policy(allow_private: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects (max 10)");
        }
        if let Some(prev) = attempt.previous().last() {
            if let Err(reason) = validate_redirect_target(attempt.url(), prev, allow_private) {
                return attempt.error(reason);
            }
        }
        attempt.follow()
    })
}

pub async fn handle_web_extract(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let url_raw = args
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'url'".to_string()))?;
    let url = validate_public_url(url_raw, ctx.config.security.allow_private_urls)?;

    let client = Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("saif-agent/0.1")
        .redirect(build_ssrf_safe_redirect_policy(
            ctx.config.security.allow_private_urls,
        ))
        .build()
        .map_err(|e| ToolError::Execution(e.to_string()))?;

    let resp = client
        .get(url.clone())
        .send()
        .await
        .map_err(|e| ToolError::Execution(format!("HTTP GET failed: {e}")))?;
    let status = resp.status().as_u16();
    let body = resp
        .text()
        .await
        .map_err(|e| ToolError::Execution(format!("body read failed: {e}")))?;

    let cleaned = html_tag_re().replace_all(&body, " ");
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(16_000).collect();

    Ok(json!({
        "success": true,
        "url": url.to_string(),
        "status": status,
        "content": truncated
    })
    .to_string())
}

pub async fn handle_web_search(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'query'".to_string()))?;

    let client = Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("saif-agent/0.1")
        .build()
        .map_err(|e| ToolError::Execution(e.to_string()))?;

    if let Some(tavily_key) = ctx.profile.secrets.get_secret("TAVILY_API_KEY") {
        let resp = client
            .post("https://api.tavily.com/search")
            .json(&json!({
                "api_key": tavily_key,
                "query": query,
                "max_results": 5
            }))
            .send()
            .await
            .map_err(|e| ToolError::Execution(format!("Tavily search failed: {e}")))?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ToolError::Execution(format!("Tavily parse failed: {e}")))?;
        return Ok(json!({
            "success": true,
            "provider": "tavily",
            "results": val.get("results").cloned().unwrap_or_else(|| json!([]))
        })
        .to_string());
    }

    if let Some(brave_key) = ctx.profile.secrets.get_secret("BRAVE_API_KEY") {
        let resp = client
            .get("https://api.search.brave.com/res/v1/web/search")
            .query(&[("q", query), ("count", "5")])
            .header("X-Subscription-Token", brave_key)
            .send()
            .await
            .map_err(|e| ToolError::Execution(format!("Brave search failed: {e}")))?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ToolError::Execution(format!("Brave parse failed: {e}")))?;
        return Ok(json!({
            "success": true,
            "provider": "brave",
            "results": val.pointer("/web/results").cloned().unwrap_or_else(|| json!([]))
        })
        .to_string());
    }

    // Fallback: DuckDuckGo Instant Answer API (free, no key needed)
    let resp = client
        .get("https://api.duckduckgo.com/")
        .query(&[("q", query), ("format", "json"), ("no_html", "1")])
        .send()
        .await
        .map_err(|e| ToolError::Execution(format!("DuckDuckGo search failed: {e}")))?;
    let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));

    Ok(json!({
        "success": true,
        "provider": "duckduckgo",
        "abstract": val.get("AbstractText").cloned().unwrap_or(Value::Null),
        "related_topics": val.get("RelatedTopics").cloned().unwrap_or_else(|| json!([]))
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forbidden(raw: &str) -> bool {
        is_forbidden_ip(raw.parse::<IpAddr>().unwrap())
    }

    #[test]
    fn blocks_ipv4_mapped_ipv6_private_ranges() {
        assert!(forbidden("::ffff:127.0.0.1"));
        assert!(forbidden("::ffff:169.254.169.254"));
        assert!(forbidden("::ffff:100.64.0.1"));
        assert!(forbidden("::ffff:10.0.0.5"));
        assert!(!forbidden("::ffff:8.8.8.8"));
    }

    #[test]
    fn blocks_ipv6_link_local_multicast_unspecified_loopback_ula() {
        assert!(forbidden("fe80::1"));
        assert!(forbidden("ff02::1"));
        assert!(forbidden("::"));
        assert!(forbidden("::1"));
        assert!(forbidden("fd00::1"));
        assert!(!forbidden("2606:4700:4700::1111"));
    }

    #[test]
    fn validate_public_url_rejects_mapped_and_link_local_literals() {
        for url in [
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/latest/meta-data",
            "http://[::ffff:0:127.0.0.1]/",
            "http://[64:ff9b::127.0.0.1]/",
            "http://[64:ff9b::169.254.169.254]/latest/meta-data",
            "http://[64:ff9b:1::127.0.0.1]/",
            "http://[2002:7f00:0001::]/",
            "http://[2001:0000:a9fe:a9fe::]/",
            "http://[::169.254.169.254]/",
            "http://[fec0::1]/",
            "http://[100::1]/",
            "http://[fe80::1]/",
            "http://127.0.0.1/",
            "http://example.com\t/evil",
        ] {
            assert!(validate_public_url(url, false).is_err(), "{url}");
        }
        assert!(validate_public_url("http://[64:ff9b::8.8.8.8]/", false).is_ok());
        assert!(validate_public_url("http://[::ffff:8.8.8.8]/", false).is_ok());
        assert!(validate_public_url("http://[::ffff:127.0.0.1]/", true).is_ok());
    }
}
