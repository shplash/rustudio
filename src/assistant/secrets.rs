//! Secure credential storage, endpoint validation, and secret redaction for AI Assistant.
//!
//! Secrets (provider API keys, OpenAI OAuth access/refresh/ID tokens, and client registration
//! metadata) are NEVER stored in `~/.config/rustudio/assistant_byok.json`, conversation histories,
//! or `localStorage` (for OAuth tokens on web). On native platforms they are routed through
//! `rustudio_account::store` (iOS Keychain via FFI, macOS Keychain / Windows Credential Manager /
//! Linux Secret Service via `keyring`, with atomic `0o600` local fallback only when a Linux
//! desktop lacks a Secret Service daemon).

use std::collections::HashSet;

pub const OAUTH_OPENAI_SESSION_SLOT: &str = "assistant-oauth-openai-session";
pub const OAUTH_OPENAI_CLIENT_SLOT: &str = "assistant-oauth-openai-client";
pub const OAUTH_OPENAI_HOST_SLOT: &str = "assistant-oauth-openai-host";
pub const GPT_LIVE_GATEWAY_URL_SLOT: &str = "assistant-gpt-live-gateway-url";

const RESERVED_HEADER_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "x-goog-api-key",
    "host",
    "content-length",
    "content-type",
    "transfer-encoding",
    "connection",
    "cookie",
];

fn sanitize_slot_id(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

pub fn provider_key_slot(provider_id: &str) -> String {
    format!("assistant-provider-key-{}", sanitize_slot_id(provider_id))
}

#[cfg(test)]
thread_local! {
    static TEST_SECRETS: std::cell::RefCell<std::collections::HashMap<String, String>> =
        Default::default();
}

#[cfg(all(target_arch = "wasm32", not(test)))]
thread_local! {
    static WEB_MEM_SECRETS: std::cell::RefCell<std::collections::HashMap<String, String>> =
        Default::default();
}

pub fn load_secret(slot: &str) -> Option<String> {
    #[cfg(test)]
    {
        return TEST_SECRETS
            .with(|m| m.borrow().get(slot).cloned())
            .filter(|s| !s.trim().is_empty());
    }
    #[cfg(all(not(test), not(target_arch = "wasm32")))]
    {
        match rustudio_account::store::load(slot) {
            Ok(Some((bytes, _))) => String::from_utf8(bytes)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            Ok(None) | Err(_) => None,
        }
    }
    #[cfg(all(not(test), target_arch = "wasm32"))]
    {
        if slot.starts_with("assistant-oauth-") {
            return WEB_MEM_SECRETS
                .with(|m| m.borrow().get(slot).cloned())
                .filter(|s| !s.trim().is_empty());
        }
        rustudio_account::store::load_str(slot)
    }
}

pub fn save_secret(slot: &str, value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        delete_secret(slot)?;
        return Ok("Cleared".into());
    }
    #[cfg(test)]
    {
        TEST_SECRETS.with(|m| m.borrow_mut().insert(slot.to_string(), trimmed.to_string()));
        return Ok("Test Keyring".into());
    }
    #[cfg(all(not(test), not(target_arch = "wasm32")))]
    {
        let backend = rustudio_account::store::save(slot, trimmed.as_bytes())
            .map_err(|e| format!("Failed to store credential securely: {e}"))?;
        let label = match backend {
            rustudio_account::StorageBackend::Keyring => {
                if cfg!(target_os = "ios") {
                    "iOS Keychain"
                } else {
                    "OS Keyring"
                }
            }
            rustudio_account::StorageBackend::LocalFile => "Protected local file (0600)",
        };
        Ok(label.into())
    }
    #[cfg(all(not(test), target_arch = "wasm32"))]
    {
        if slot.starts_with("assistant-oauth-") {
            WEB_MEM_SECRETS.with(|m| m.borrow_mut().insert(slot.to_string(), trimmed.to_string()));
            return Ok("Browser session memory (not persisted)".into());
        }
        rustudio_account::store::save_str(slot, trimmed);
        Ok("Browser storage".into())
    }
}

pub fn delete_secret(slot: &str) -> Result<(), String> {
    #[cfg(test)]
    {
        TEST_SECRETS.with(|m| m.borrow_mut().remove(slot));
        return Ok(());
    }
    #[cfg(all(not(test), not(target_arch = "wasm32")))]
    {
        rustudio_account::store::delete(slot)
            .map_err(|e| format!("Failed to delete credential: {e}"))
    }
    #[cfg(all(not(test), target_arch = "wasm32"))]
    {
        if slot.starts_with("assistant-oauth-") {
            WEB_MEM_SECRETS.with(|m| m.borrow_mut().remove(slot));
            return Ok(());
        }
        rustudio_account::store::delete_str(slot);
        Ok(())
    }
}

pub fn get_provider_key(provider_id: &str) -> Option<String> {
    load_secret(&provider_key_slot(provider_id))
}

pub fn set_provider_key(provider_id: &str, key: &str) -> Result<String, String> {
    save_secret(&provider_key_slot(provider_id), key)
}

pub fn has_provider_key(provider_id: &str) -> bool {
    get_provider_key(provider_id).is_some()
}

pub fn delete_provider_key(provider_id: &str) -> Result<(), String> {
    delete_secret(&provider_key_slot(provider_id))
}

/// Redacts exact known secrets as well as common API key / bearer / cookie token patterns
/// so no error banner, log line, or popup accidentally surfaces a credential.
pub fn redact_secrets(text: &str, extra_secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in extra_secrets {
        let s = secret.trim();
        if s.len() >= 6 && out.contains(s) {
            out = out.replace(s, "<redacted>");
        }
    }
    out = scrub_prefixed_tokens(&out, "Bearer ");
    out = scrub_prefixed_tokens(&out, "bearer ");
    out = scrub_prefixed_tokens(&out, "x-api-key:");
    out = scrub_prefixed_tokens(&out, "x-goog-api-key:");
    out = scrub_prefixed_tokens(&out, "sk-");
    out = scrub_prefixed_tokens(&out, "AIza");
    out = scrub_prefixed_tokens(&out, ".ROBLOSECURITY=");
    out = scrub_prefixed_tokens(&out, "refresh_token=");
    out = scrub_prefixed_tokens(&out, "access_token=");
    out = scrub_prefixed_tokens(&out, "id_token=");
    out
}

fn scrub_prefixed_tokens(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let is_header_label = prefix.ends_with(':') || prefix.ends_with('=');
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos]);
        if is_header_label || prefix.eq_ignore_ascii_case("bearer ") {
            out.push_str(prefix);
            let after_prefix = &rest[pos + prefix.len()..];
            let ws_len = after_prefix
                .find(|c: char| !c.is_ascii_whitespace())
                .unwrap_or(after_prefix.len());
            out.push_str(&after_prefix[..ws_len]);
            let token_start = &after_prefix[ws_len..];
            let token_end = token_start
                .find(|c: char| {
                    c.is_ascii_whitespace()
                        || matches!(c, '"' | '\'' | ',' | ';' | '&' | ')' | '}' | ']')
                })
                .unwrap_or(token_start.len());
            if token_end > 0 {
                out.push_str("<redacted>");
            }
            rest = &token_start[token_end..];
        } else {
            let token_start = &rest[pos..];
            let token_end = token_start
                .find(|c: char| {
                    c.is_ascii_whitespace()
                        || matches!(c, '"' | '\'' | ',' | ';' | '&' | ')' | '}' | ']')
                })
                .unwrap_or(token_start.len());
            if token_end >= 8 {
                out.push_str("<redacted>");
                rest = &token_start[token_end..];
            } else {
                out.push_str(prefix);
                rest = &rest[pos + prefix.len()..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedOrigin<'a> {
    scheme: &'a str,
    host: &'a str,
    port: u16,
}

fn parse_origin(url: &str) -> Result<ParsedOrigin<'_>, String> {
    let trimmed = url.trim();
    let (scheme, after_scheme) = if let Some(s) = trimmed.strip_prefix("https://") {
        ("https", s)
    } else if let Some(s) = trimmed.strip_prefix("http://") {
        ("http", s)
    } else if let Some((s, _)) = trimmed.split_once("://") {
        return Err(format!("Unsupported URL scheme '{s}'; use https:// (or http:// for localhost)."));
    } else {
        return Err("Endpoint URL must start with https:// or http://.".into());
    };
    let authority_end = after_scheme
        .find(|c| matches!(c, '/' | '?' | '#'))
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return Err("Endpoint URL is missing a hostname.".into());
    }
    if authority.contains('@') {
        return Err("Endpoint URL must not embed credentials (user:pass@host).".into());
    }
    let (host, port) = if authority.starts_with('[') {
        let Some(end_bracket) = authority.find(']') else {
            return Err("Malformed IPv6 host in URL.".into());
        };
        let h = &authority[..=end_bracket];
        let rem = &authority[end_bracket + 1..];
        let p = parse_optional_port(rem, scheme)?;
        (h, p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        if p_str.is_empty() || !p_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err("Invalid port number in URL.".into());
        }
        let p = p_str.parse::<u16>().map_err(|_| "Invalid port number in URL.".to_string())?;
        (h, p)
    } else {
        (authority, default_port(scheme))
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Endpoint hostname is invalid.".into());
    }
    Ok(ParsedOrigin { scheme, host, port })
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "https" {
        443
    } else {
        80
    }
}

fn parse_optional_port(rem: &str, scheme: &str) -> Result<u16, String> {
    if rem.is_empty() {
        return Ok(default_port(scheme));
    }
    let Some(p_str) = rem.strip_prefix(':') else {
        return Err("Malformed authority in URL.".into());
    };
    p_str
        .parse::<u16>()
        .map_err(|_| "Invalid port number in URL.".to_string())
}

pub fn is_loopback_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "localhost" || h == "127.0.0.1" || h == "[::1]" || h == "::1"
}

fn is_private_lan_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h.ends_with(".local") || h.ends_with(".internal") {
        return true;
    }
    let octets: Vec<&str> = h.split('.').collect();
    if octets.len() == 4 && octets.iter().all(|o| o.parse::<u8>().is_ok()) {
        let a: u8 = octets[0].parse().unwrap_or(0);
        let b: u8 = octets[1].parse().unwrap_or(0);
        return a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b));
    }
    false
}

pub fn is_loopback_url(url: &str) -> bool {
    parse_origin(url).is_ok_and(|o| is_loopback_host(o.host))
}

/// Validates a provider base URL before storing or sending credentials to it.
pub fn validate_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Base URL cannot be empty.".into());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Base URL must not contain whitespace or control characters.".into());
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err("Base URL must not contain query parameters or fragments.".into());
    }
    let origin = parse_origin(trimmed)?;
    if origin.scheme == "http" && !is_loopback_host(origin.host) && !is_private_lan_host(origin.host)
    {
        return Err(
            "Insecure http:// URLs are only permitted for localhost or private LAN hosts; use https:// for remote endpoints."
                .into(),
        );
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

/// Validates user-configured custom headers: rejects control characters, CRLF injection,
/// duplicate names, and reserved security/transport headers.
pub fn validate_custom_headers(headers: &[(String, String)]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::with_capacity(headers.len());
    let mut seen = HashSet::new();
    for (raw_name, raw_val) in headers {
        let name = raw_name.trim();
        let val = raw_val.trim();
        if name.is_empty() && val.is_empty() {
            continue;
        }
        if name.is_empty() {
            return Err("Custom header name cannot be empty.".into());
        }
        if !is_valid_http_header_name(name) {
            return Err(format!("Invalid custom header name '{name}'."));
        }
        if val.chars().any(|c| matches!(c, '\r' | '\n' | '\0') || (c.is_control() && c != '\t')) {
            return Err(format!("Custom header '{name}' contains invalid control characters."));
        }
        let lower = name.to_ascii_lowercase();
        if RESERVED_HEADER_NAMES.contains(&lower.as_str()) {
            return Err(format!(
                "Header '{name}' is reserved for protocol/authentication handling and cannot be set in Custom Headers."
            ));
        }
        if !seen.insert(lower) {
            return Err(format!("Duplicate custom header '{name}'."));
        }
        out.push((name.to_string(), val.to_string()));
    }
    Ok(out)
}

fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
                    | b'0'..=b'9'
                    | b'A'..=b'Z'
                    | b'a'..=b'z'
            )
        })
}

/// Verifies `request_url` resolves to the exact same `(scheme, host, port)` as `base_url`
/// so credentials are never forwarded to an unrelated host.
pub fn credential_host_matches(base_url: &str, request_url: &str) -> bool {
    let Ok(a) = parse_origin(base_url) else {
        return false;
    };
    let Ok(b) = parse_origin(request_url) else {
        return false;
    };
    a.scheme == b.scheme && a.host.eq_ignore_ascii_case(b.host) && a.port == b.port
}

#[cfg(test)]
pub(crate) fn clear_test_secrets() {
    TEST_SECRETS.with(|m| m.borrow_mut().clear());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_key_roundtrip_and_clear() {
        clear_test_secrets();
        assert!(!has_provider_key("xingchi"));
        let backend = set_provider_key("xingchi", "  test-token-12345  ").unwrap();
        assert!(!backend.is_empty());
        assert_eq!(get_provider_key("xingchi").as_deref(), Some("test-token-12345"));
        assert!(has_provider_key("xingchi"));
        set_provider_key("xingchi", "   ").unwrap();
        assert!(!has_provider_key("xingchi"));
    }

    #[test]
    fn redact_secrets_scrubs_keys_headers_and_tokens() {
        let msg = "POST https://api.example.com failed: Authorization: Bearer topsecret999, x-api-key: abc_xyz_12345, sk-proj-9988776655";
        let redacted = redact_secrets(msg, &["custom-secret-value"]);
        assert!(!redacted.contains("topsecret999"));
        assert!(!redacted.contains("abc_xyz_12345"));
        assert!(!redacted.contains("9988776655"));
        assert!(redacted.contains("<redacted>"));

        let with_custom = redact_secrets("leaked custom-secret-value in trace", &["custom-secret-value"]);
        assert!(!with_custom.contains("custom-secret-value"));
        assert!(with_custom.contains("<redacted>"));
    }

    #[test]
    fn validate_base_url_enforces_https_and_rejects_embedded_creds() {
        assert_eq!(
            validate_base_url("https://api.xingchiapi.com/").unwrap(),
            "https://api.xingchiapi.com"
        );
        assert!(validate_base_url("http://localhost:11434/v1").is_ok());
        assert!(validate_base_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_base_url("http://remote.example.com/v1").is_err());
        assert!(validate_base_url("https://user:pass@api.example.com").is_err());
        assert!(validate_base_url("ftp://api.example.com").is_err());
        assert!(validate_base_url("https://api.example.com/v1?foo=bar").is_err());
    }

    #[test]
    fn validate_custom_headers_blocks_crlf_and_reserved_names() {
        let ok = validate_custom_headers(&[
            ("X-Custom-Tenant".into(), "acme".into()),
            ("".into(), "".into()),
        ])
        .unwrap();
        assert_eq!(ok, vec![("X-Custom-Tenant".into(), "acme".into())]);

        assert!(validate_custom_headers(&[("Authorization".into(), "Bearer foo".into())]).is_err());
        assert!(validate_custom_headers(&[("Cookie".into(), "a=b".into())]).is_err());
        assert!(validate_custom_headers(&[("X-Test".into(), "bad\r\nInjected: 1".into())]).is_err());
        assert!(validate_custom_headers(&[
            ("X-Dup".into(), "1".into()),
            ("x-dup".into(), "2".into()),
        ])
        .is_err());
    }

    #[test]
    fn credential_host_matches_checks_origin_strictly() {
        assert!(credential_host_matches(
            "https://api.xingchiapi.com",
            "https://api.xingchiapi.com/v1/responses"
        ));
        assert!(!credential_host_matches(
            "https://api.xingchiapi.com",
            "https://evil.example.com/v1/responses"
        ));
        assert!(!credential_host_matches(
            "https://api.xingchiapi.com",
            "http://api.xingchiapi.com/v1/responses"
        ));
        assert!(!credential_host_matches(
            "https://api.xingchiapi.com:8443",
            "https://api.xingchiapi.com/v1/responses"
        ));
    }
}
