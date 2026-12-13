//! Official OAuth & subscription authentication manager for Rustudio AI Assistant.
//!
//! Supported subscription authentication:
//! - **OpenAI "Sign in with ChatGPT" (SIWC)**: Official Open-Source PKCE OAuth 2.0 flow
//!   using OIDC discovery (`https://auth.openai.com/.well-known/openid-configuration`),
//!   dynamic client registration (`dynamic_agent_client` + `ext_agent_host_id`),
//!   loopback RFC 8252 callback (`http://127.0.0.1:<port>/auth/callback`),
//!   `S256` PKCE + `state`/`nonce` CSRF checks, cryptographic JWT `id_token` signature
//!   verification (RS256 / ES256 via `ring` against provider JWKS), `chatgpt.tokens.use.direct`
//!   scope verification, serialized refresh locking, and OAuth token revocation on sign-out.
//!
//! Explicitly unsupported (by provider policy):
//! - **Anthropic Consumer Claude / Claude Code OAuth**: Anthropic's terms restrict consumer
//!   `claude.ai` OAuth tokens to official first-party Claude Code surfaces. Rustudio never
//!   impersonates official clients or extracts tokens from external apps; users authenticate
//!   to Anthropic via an official Console API Key (`x-api-key`) or user-controlled gateway.
//!
//! Security guarantees:
//! - OAuth tokens and client metadata are persisted strictly via `secrets.rs` (OS Keychain /
//!   Keyring on native; never in `assistant_byok.json`, conversation files, or `localStorage`).
//! - Never falls back silently from OAuth subscription mode to paid API-key billing.
//! - Redacts all secrets before surfacing errors or UI status messages.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};
use sha2::{Digest, Sha256};

use super::secrets;

pub const OPENAI_ISSUER: &str = "https://auth.openai.com";
pub const OPENAI_SIWC_REQUIRED_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const OPENAI_SIWC_SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const OPENAI_SIWC_RESOURCE: &str = "https://api.openai.com/v1";
pub const CALLBACK_PATH: &str = "/auth/callback";
pub const DEFAULT_EXPIRY_LEEWAY_SECS: i64 = 120;

#[cfg(not(target_arch = "wasm32"))]
static REFRESH_MUTEX: Mutex<()> = Mutex::new(());

/// Official Anthropic authentication policy descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnthropicAuthStatus {
    pub consumer_oauth_supported: bool,
    pub policy_summary: &'static str,
    pub compliance_reference: &'static str,
    pub recommended_alternative: &'static str,
}

impl AnthropicAuthStatus {
    pub fn current() -> Self {
        Self {
            consumer_oauth_supported: false,
            policy_summary: "Consumer claude.ai OAuth is restricted by Anthropic Terms & Compliance to first-party Claude Code clients. Third-party editors are not permitted to use consumer subscription OAuth tokens.",
            compliance_reference: "https://code.claude.com/docs/en/legal-and-compliance",
            recommended_alternative: "Use an Anthropic Console API Key (x-api-key, API Key Billing) or a user-managed enterprise gateway under Custom Providers.",
        }
    }

    pub fn attempt_consumer_oauth(&self) -> Result<(), String> {
        Err(format!(
            "Anthropic consumer Claude OAuth is unsupported: {} Reference: {}. Alternative: {}",
            self.policy_summary, self.compliance_reference, self.recommended_alternative
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcDiscovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredOAuthClient {
    pub issuer: String,
    pub client_id: String,
    pub ext_agent_host_id: String,
    pub registered_at_secs: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiOAuthSession {
    pub issuer: String,
    pub client_id: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    pub expires_at_epoch_secs: i64,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub account_plan: Option<String>,
}

impl OpenAiOAuthSession {
    pub fn is_expired_or_expiring(&self, now_secs: i64, leeway_secs: i64) -> bool {
        now_secs.saturating_add(leeway_secs) >= self.expires_at_epoch_secs
    }

    pub fn has_required_siwc_scope(&self) -> bool {
        self.scope
            .split_whitespace()
            .any(|s| s == OPENAI_SIWC_REQUIRED_SCOPE)
    }

    pub fn account_summary(&self) -> String {
        let who = self
            .email
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.subject.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or("ChatGPT Account");
        match self.account_plan.as_deref().filter(|s| !s.is_empty()) {
            Some(plan) => format!("{who} ({plan})"),
            None => who.to_string(),
        }
    }

    pub fn secrets_slice(&self) -> Vec<&str> {
        let mut out = Vec::new();
        if !self.access_token.is_empty() {
            out.push(self.access_token.as_str());
        }
        if let Some(rt) = self.refresh_token.as_deref().filter(|s| !s.is_empty()) {
            out.push(rt);
        }
        if let Some(id) = self.id_token.as_deref().filter(|s| !s.is_empty()) {
            out.push(id);
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthLoginChallenge {
    pub state: String,
    pub nonce: String,
    pub code_verifier: String,
    pub code_challenge: String,
    pub redirect_uri: String,
    pub authorize_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedIdTokenClaims {
    pub subject: String,
    pub email: Option<String>,
    pub account_plan: Option<String>,
    pub nonce: Option<String>,
    pub issuer: String,
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct JwksDocument {
    #[serde(default)]
    pub keys: Vec<JwkKey>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct JwkKey {
    #[serde(default)]
    pub kty: String,
    #[serde(default)]
    pub kid: Option<String>,
    #[serde(default)]
    pub alg: Option<String>,
    #[serde(default)]
    pub crv: Option<String>,
    #[serde(default)]
    pub n: Option<String>,
    #[serde(default)]
    pub e: Option<String>,
    #[serde(default)]
    pub x: Option<String>,
    #[serde(default)]
    pub y: Option<String>,
}

pub fn now_epoch_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn load_openai_session() -> Option<OpenAiOAuthSession> {
    let raw = secrets::load_secret(secrets::OAUTH_OPENAI_SESSION_SLOT)?;
    serde_json::from_str::<OpenAiOAuthSession>(&raw).ok()
}

pub fn save_openai_session(session: &OpenAiOAuthSession) -> Result<String, String> {
    let raw = serde_json::to_string(session)
        .map_err(|e| format!("Failed to serialize OAuth session: {e}"))?;
    secrets::save_secret(secrets::OAUTH_OPENAI_SESSION_SLOT, &raw)
}

pub fn clear_openai_session() -> Result<(), String> {
    secrets::delete_secret(secrets::OAUTH_OPENAI_SESSION_SLOT)
}

pub fn load_registered_client(expected_issuer: &str) -> Option<RegisteredOAuthClient> {
    let raw = secrets::load_secret(secrets::OAUTH_OPENAI_CLIENT_SLOT)?;
    let client = serde_json::from_str::<RegisteredOAuthClient>(&raw).ok()?;
    if issuers_match(&client.issuer, expected_issuer) && !client.client_id.trim().is_empty() {
        Some(client)
    } else {
        None
    }
}

pub fn save_registered_client(client: &RegisteredOAuthClient) -> Result<String, String> {
    let raw = serde_json::to_string(client)
        .map_err(|e| format!("Failed to serialize OAuth client metadata: {e}"))?;
    secrets::save_secret(secrets::OAUTH_OPENAI_CLIENT_SLOT, &raw)
}

pub fn pkce_s256_challenge(verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let digest = hasher.finalize();
    URL_SAFE_NO_PAD.encode(digest)
}

pub fn generate_random_urlsafe(num_bytes: usize) -> Result<String, String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use ring::rand::{SecureRandom, SystemRandom};
        let rng = SystemRandom::new();
        let mut buf = vec![0u8; num_bytes.max(16)];
        rng.fill(&mut buf)
            .map_err(|_| "OS CSPRNG failure generating OAuth entropy.".to_string())?;
        Ok(URL_SAFE_NO_PAD.encode(&buf))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = num_bytes;
        Err("CSPRNG OAuth challenge generation requires native desktop/mobile target.".into())
    }
}

fn normalize_issuer(s: &str) -> &str {
    s.trim().trim_end_matches('/')
}

pub fn issuers_match(a: &str, b: &str) -> bool {
    normalize_issuer(a).eq_ignore_ascii_case(normalize_issuer(b))
}

pub fn validate_oauth_endpoint_url(endpoint: &str, expected_issuer: &str) -> Result<(), String> {
    let parsed = url::Url::parse(endpoint.trim())
        .map_err(|e| format!("Invalid OAuth endpoint URL '{endpoint}': {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("OAuth endpoint must not embed credentials.".into());
    }
    let issuer_url = url::Url::parse(normalize_issuer(expected_issuer))
        .map_err(|e| format!("Invalid OAuth issuer URL: {e}"))?;
    if parsed.scheme() == "https" {
        return Ok(());
    }
    if parsed.scheme() == "http"
        && issuer_url.scheme() == "http"
        && parsed
            .host_str()
            .is_some_and(secrets::is_loopback_host)
        && secrets::credential_host_matches(expected_issuer, endpoint)
    {
        return Ok(());
    }
    Err(format!(
        "OAuth endpoint '{endpoint}' must use https:// (except loopback mock issuer in tests)."
    ))
}

pub fn validate_loopback_redirect_uri(redirect_uri: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(redirect_uri.trim())
        .map_err(|e| format!("Invalid OAuth redirect URI: {e}"))?;
    if parsed.scheme() != "http" {
        return Err("Loopback OAuth redirect URI must use http://.".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("OAuth redirect URI must not contain userinfo.".into());
    }
    let host = parsed.host_str().unwrap_or("");
    if host != "127.0.0.1" {
        return Err("OpenAI ChatGPT OAuth loopback redirect host must be 127.0.0.1 (localhost is not accepted).".into());
    }
    if parsed.port().is_none() {
        return Err("OAuth redirect URI must specify an explicit loopback port.".into());
    }
    if parsed.path() != CALLBACK_PATH {
        return Err(format!("OAuth redirect URI path must be {CALLBACK_PATH}."));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("OAuth redirect URI base must not include query or fragment.".into());
    }
    Ok(parsed)
}

/// Backwards-compatible challenge helper used by unit tests and callers that
/// already have a registered client. Production sign-in uses the full agent
/// parameters in build_agent_auth_challenge.
pub fn build_auth_challenge(
    discovery: &OidcDiscovery,
    client_id: &str,
    redirect_uri: &str,
) -> Result<OAuthLoginChallenge, String> {
    build_agent_auth_challenge(discovery, client_id, redirect_uri, "rustudio-test-host", None, None)
}

/// Builds the documented Sign in with ChatGPT open-source client flow.
/// First-time registration uses client_id=dynamic_agent_client and the returned
/// callback's issued client_id must be persisted before token exchange.
pub fn build_agent_auth_challenge(
    discovery: &OidcDiscovery,
    client_id: &str,
    redirect_uri: &str,
    ext_agent_host_id: &str,
    id_token_hint: Option<&str>,
    login_hint: Option<&str>,
) -> Result<OAuthLoginChallenge, String> {
    if client_id.trim().is_empty() {
        return Err("OAuth client_id is empty.".into());
    }
    if ext_agent_host_id.trim().is_empty() {
        return Err("OpenAI OAuth requires a stable ext_agent_host_id.".into());
    }
    validate_oauth_endpoint_url(&discovery.authorization_endpoint, &discovery.issuer)?;
    let _ = validate_loopback_redirect_uri(redirect_uri)?;

    let state = generate_random_urlsafe(24)?;
    let nonce = generate_random_urlsafe(24)?;
    let code_verifier = generate_random_urlsafe(48)?;
    let code_challenge = pkce_s256_challenge(&code_verifier);

    let mut auth_url = url::Url::parse(&discovery.authorization_endpoint)
        .map_err(|e| format!("Invalid authorization endpoint URL: {e}"))?;
    {
        let mut q = auth_url.query_pairs_mut();
        q.append_pair("response_type", "code");
        q.append_pair("client_id", client_id.trim());
        q.append_pair("redirect_uri", redirect_uri.trim());
        q.append_pair("scope", OPENAI_SIWC_SCOPES);
        q.append_pair("resource", OPENAI_SIWC_RESOURCE);
        q.append_pair("ext_agent_host_id", ext_agent_host_id.trim());
        if client_id == "dynamic_agent_client" {
            q.append_pair("agent_name_hint", "Rustudio");
        } else {
            if let Some(hint) = id_token_hint.filter(|v| !v.trim().is_empty()) {
                q.append_pair("id_token_hint", hint);
            }
            if let Some(hint) = login_hint.filter(|v| !v.trim().is_empty()) {
                q.append_pair("login_hint", hint);
            }
        }
        q.append_pair("state", &state);
        q.append_pair("nonce", &nonce);
        q.append_pair("code_challenge", &code_challenge);
        q.append_pair("code_challenge_method", "S256");
    }

    Ok(OAuthLoginChallenge {
        state,
        nonce,
        code_verifier,
        code_challenge,
        redirect_uri: redirect_uri.trim().to_string(),
        authorize_url: auth_url.into(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthCallback {
    pub code: String,
    pub client_id: Option<String>,
    pub scope: Option<String>,
}

/// Validates the loopback callback, state and provider error, preserving the
/// issued client_id returned by OpenAI during first-time dynamic registration.
pub fn validate_callback_details(
    request_target: &str,
    expected_redirect_uri: &str,
    expected_state: &str,
) -> Result<OAuthCallback, String> {
    let expected = validate_loopback_redirect_uri(expected_redirect_uri)?;
    let base_origin = format!(
        "{}://{}:{}",
        expected.scheme(),
        expected.host_str().unwrap_or("127.0.0.1"),
        expected.port().unwrap_or(80)
    );
    let trimmed = request_target.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') || trimmed.starts_with("//") {
        return Err("Malformed OAuth callback request target.".into());
    }
    let full = url::Url::parse(&format!("{base_origin}{trimmed}"))
        .map_err(|e| format!("Malformed OAuth callback URL: {e}"))?;
    if full.path() != expected.path() {
        return Err(format!("Unexpected OAuth callback path '{}'.", full.path()));
    }

    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;
    let mut error_desc: Option<String> = None;
    let mut client_id: Option<String> = None;
    let mut scope: Option<String> = None;
    for (k, v) in full.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => error_desc = Some(v.into_owned()),
            "client_id" => client_id = Some(v.into_owned()),
            "scope" => scope = Some(v.into_owned()),
            _ => {}
        }
    }

    let got_state = state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "OAuth callback missing 'state' parameter (CSRF check failed).".to_string())?;
    if !constant_time_eq(got_state.as_bytes(), expected_state.as_bytes()) {
        return Err("OAuth callback 'state' mismatch (CSRF protection triggered).".into());
    }
    if let Some(err) = error {
        let msg = match error_desc {
            Some(desc) if !desc.trim().is_empty() => format!("OAuth sign-in denied ({err}): {desc}"),
            _ => format!("OAuth sign-in denied ({err})."),
        };
        return Err(secrets::redact_secrets(&msg, &[]));
    }

    let got_code = code
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "OAuth callback missing authorization 'code'.".to_string())?;

    Ok(OAuthCallback {
        code: got_code,
        client_id: client_id.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()),
        scope: scope.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()),
    })
}

/// Compatibility wrapper for tests and code paths that need only the code.
pub fn validate_callback_request(
    request_target: &str,
    expected_redirect_uri: &str,
    expected_state: &str,
) -> Result<String, String> {
    Ok(validate_callback_details(request_target, expected_redirect_uri, expected_state)?.code)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Cryptographically verifies a JWT `id_token` against JWKS using `ring` (`RS256` / `ES256`),
/// validates `iss`, `aud`, `exp`, `nbf`, and `nonce`, and extracts identity/plan claims.
#[cfg(not(target_arch = "wasm32"))]
pub fn verify_id_token(
    id_token: &str,
    jwks: &JwksDocument,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: Option<&str>,
    now_secs: i64,
) -> Result<VerifiedIdTokenClaims, String> {
    let parts: Vec<&str> = id_token.trim().split('.').collect();
    if parts.len() != 3 {
        return Err("Malformed JWT id_token (expected 3 dot-separated parts).".into());
    }
    let header_bytes = URL_SAFE_NO_PAD
        .decode(parts[0])
        .map_err(|_| "Invalid JWT header base64url encoding.".to_string())?;
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| "Invalid JWT payload base64url encoding.".to_string())?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| "Invalid JWT signature base64url encoding.".to_string())?;

    let header: J = serde_json::from_slice(&header_bytes)
        .map_err(|_| "Invalid JWT header JSON.".to_string())?;
    let payload: J = serde_json::from_slice(&payload_bytes)
        .map_err(|_| "Invalid JWT payload JSON.".to_string())?;

    let alg = header
        .get("alg")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "JWT header missing 'alg'.".to_string())?;
    if alg != "RS256" && alg != "ES256" {
        return Err(format!("Unsupported or insecure JWT algorithm '{alg}'."));
    }
    let kid = header.get("kid").and_then(|s| s.as_str());

    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let candidate_keys: Vec<&JwkKey> = if let Some(target_kid) = kid {
        let matched: Vec<&JwkKey> = jwks
            .keys
            .iter()
            .filter(|k| k.kid.as_deref() == Some(target_kid))
            .collect();
        if matched.is_empty() {
            return Err(format!("JWKS contains no key matching kid '{target_kid}'."));
        }
        matched
    } else {
        jwks.keys.iter().collect()
    };

    let mut verified = false;
    for jwk in candidate_keys {
        if verify_jwt_with_jwk(alg, signing_input.as_bytes(), &sig_bytes, jwk).is_ok() {
            verified = true;
            break;
        }
    }
    if !verified {
        return Err("JWT id_token signature verification failed against JWKS.".into());
    }

    let iss = payload
        .get("iss")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "JWT payload missing 'iss'.".to_string())?;
    if !issuers_match(iss, expected_issuer) {
        return Err(format!("JWT issuer mismatch: got '{iss}', expected '{expected_issuer}'."));
    }

    let aud_ok = match payload.get("aud") {
        Some(J::String(s)) => s == expected_client_id,
        Some(J::Array(arr)) => arr.iter().any(|x| x.as_str() == Some(expected_client_id)),
        _ => false,
    };
    if !aud_ok {
        return Err("JWT audience ('aud') does not include this client_id.".into());
    }

    let exp = payload
        .get("exp")
        .and_then(|n| n.as_i64())
        .ok_or_else(|| "JWT payload missing numeric 'exp'.".to_string())?;
    if now_secs > exp.saturating_add(60) {
        return Err("JWT id_token has expired.".into());
    }
    if let Some(nbf) = payload.get("nbf").and_then(|n| n.as_i64()) {
        if now_secs.saturating_add(60) < nbf {
            return Err("JWT id_token is not valid yet ('nbf').".into());
        }
    }

    let token_nonce = payload
        .get("nonce")
        .and_then(|s| s.as_str())
        .map(str::to_string);
    if let Some(exp_nonce) = expected_nonce {
        match token_nonce.as_deref() {
            Some(got) if constant_time_eq(got.as_bytes(), exp_nonce.as_bytes()) => {}
            _ => return Err("JWT id_token 'nonce' mismatch.".into()),
        }
    }

    let subject = payload
        .get("sub")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let email = payload
        .get("email")
        .and_then(|s| s.as_str())
        .map(str::to_string);
    let account_plan = payload
        .pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type")
        .or_else(|| payload.get("chatgpt_plan_type"))
        .and_then(|s| s.as_str())
        .map(str::to_string);

    let mut scopes = Vec::new();
    if let Some(s) = payload.get("scope").and_then(|v| v.as_str()) {
        scopes.extend(s.split_whitespace().map(str::to_string));
    }
    if let Some(arr) = payload.get("scp").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                scopes.push(s.to_string());
            }
        }
    }

    Ok(VerifiedIdTokenClaims {
        subject,
        email,
        account_plan,
        nonce: token_nonce,
        issuer: iss.to_string(),
        scopes,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_jwt_with_jwk(alg: &str, msg: &[u8], sig: &[u8], jwk: &JwkKey) -> Result<(), String> {
    if let Some(jwk_alg) = jwk.alg.as_deref() {
        if jwk_alg != alg {
            return Err("JWK alg mismatch".into());
        }
    }
    match alg {
        "RS256" => {
            if jwk.kty != "RSA" {
                return Err("Expected RSA JWK".into());
            }
            let n = URL_SAFE_NO_PAD
                .decode(jwk.n.as_deref().ok_or("Missing JWK 'n'")?)
                .map_err(|_| "Invalid JWK 'n'")?;
            let e = URL_SAFE_NO_PAD
                .decode(jwk.e.as_deref().ok_or("Missing JWK 'e'")?)
                .map_err(|_| "Invalid JWK 'e'")?;
            let key = ring::signature::RsaPublicKeyComponents { n, e };
            key.verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, msg, sig)
                .map_err(|_| "RS256 signature invalid".into())
        }
        "ES256" => {
            if jwk.kty != "EC" || jwk.crv.as_deref() != Some("P-256") {
                return Err("Expected P-256 EC JWK".into());
            }
            let x = URL_SAFE_NO_PAD
                .decode(jwk.x.as_deref().ok_or("Missing JWK 'x'")?)
                .map_err(|_| "Invalid JWK 'x'")?;
            let y = URL_SAFE_NO_PAD
                .decode(jwk.y.as_deref().ok_or("Missing JWK 'y'")?)
                .map_err(|_| "Invalid JWK 'y'")?;
            if x.len() > 32 || y.len() > 32 {
                return Err("Invalid P-256 coordinate length".into());
            }
            let mut point = [0u8; 65];
            point[0] = 0x04;
            point[1 + (32 - x.len())..33].copy_from_slice(&x);
            point[33 + (32 - y.len())..65].copy_from_slice(&y);
            let key = ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P256_SHA256_FIXED,
                &point[..],
            );
            key.verify(msg, sig)
                .map_err(|_| "ES256 signature invalid".into())
        }
        _ => Err("Unsupported JWT algorithm".into()),
    }
}

pub fn check_siwc_scope(granted_scope: &str, claims: Option<&VerifiedIdTokenClaims>) -> Result<(), String> {
    if granted_scope
        .split_whitespace()
        .any(|s| s == OPENAI_SIWC_REQUIRED_SCOPE)
    {
        return Ok(());
    }
    if let Some(c) = claims {
        if c.scopes.iter().any(|s| s == OPENAI_SIWC_REQUIRED_SCOPE) {
            return Ok(());
        }
    }
    Err(format!(
        "OpenAI OAuth token is missing required scope '{OPENAI_SIWC_REQUIRED_SCOPE}'. Cannot authorize ChatGPT subscription model access; please re-authenticate."
    ))
}

#[cfg(not(target_arch = "wasm32"))]
fn oauth_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_oidc_discovery(issuer: &str) -> Result<OidcDiscovery, String> {
    let norm = normalize_issuer(issuer);
    validate_oauth_endpoint_url(norm, norm)?;
    let url = format!("{norm}/.well-known/openid-configuration");
    let agent = oauth_http_agent();
    let resp = agent
        .get(&url)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| format!("OIDC discovery failed for {norm}: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .into_body()
        .read_to_string()
        .map_err(|e| format!("Failed reading OIDC discovery body: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("OIDC discovery returned HTTP {status}"));
    }
    let disc: OidcDiscovery =
        serde_json::from_str(&text).map_err(|e| format!("Invalid OIDC discovery JSON: {e}"))?;
    if !issuers_match(&disc.issuer, norm) {
        return Err(format!(
            "OIDC discovery issuer mismatch: '{}' vs '{norm}'",
            disc.issuer
        ));
    }
    validate_oauth_endpoint_url(&disc.authorization_endpoint, &disc.issuer)?;
    validate_oauth_endpoint_url(&disc.token_endpoint, &disc.issuer)?;
    validate_oauth_endpoint_url(&disc.jwks_uri, &disc.issuer)?;
    if let Some(rev) = disc.revocation_endpoint.as_deref() {
        validate_oauth_endpoint_url(rev, &disc.issuer)?;
    }
    if let Some(reg) = disc.registration_endpoint.as_deref() {
        validate_oauth_endpoint_url(reg, &disc.issuer)?;
    }
    Ok(disc)
}

#[cfg(not(target_arch = "wasm32"))]
fn generate_host_uuid() -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "OS CSPRNG failure generating OpenAI OAuth host ID.".to_string())?;
    // RFC 4122 UUIDv4 variant/version bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "urn:uuid:{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11],
        bytes[12], bytes[13], bytes[14], bytes[15]
    ))
}

pub fn resolve_issued_client_id(
    registered_client_id: &str,
    callback_client_id: Option<&str>,
) -> Result<String, String> {
    if registered_client_id == "dynamic_agent_client" {
        return callback_client_id
            .map(str::trim)
            .filter(|id| !id.is_empty() && *id != "dynamic_agent_client")
            .map(str::to_string)
            .ok_or_else(|| "OpenAI did not return the issued client_id for first-time registration.".into());
    }
    if callback_client_id.is_some_and(|id| id != registered_client_id) {
        return Err("OpenAI OAuth callback client_id did not match the saved registration.".into());
    }
    Ok(registered_client_id.to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn is_supported_host_id(value: &str) -> bool {
    let value = value.trim();
    if let Some(uuid) = value.strip_prefix("urn:uuid:") {
        let parts: Vec<&str> = uuid.split('-').collect();
        return parts.len() == 5
            && [8, 4, 4, 4, 12].iter().zip(parts.iter()).all(|(len, part)| {
                part.len() == *len && part.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
    }
    value.strip_prefix("urn:ietf:params:oauth:jwk-thumbprint:").is_some_and(|id| !id.is_empty())
        || value.strip_prefix("did:key:").is_some_and(|id| !id.is_empty())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn ensure_registered_client(
    issuer: &str,
    _discovery: &OidcDiscovery,
) -> Result<RegisteredOAuthClient, String> {
    let normalized_issuer = normalize_issuer(issuer).to_string();
    let existing = load_registered_client(issuer);

    // Preserve a supported host ID from an older client record when migrating
    // to the dedicated host slot. Otherwise create one UUIDv4 and persist it.
    let host_slot = secrets::OAUTH_OPENAI_HOST_SLOT;
    let ext_agent_host_id = match secrets::load_secret(host_slot) {
        Some(id) if is_supported_host_id(&id) => id,
        _ => {
            let previous = existing.as_ref()
                .map(|client| client.ext_agent_host_id.as_str())
                .filter(|id| is_supported_host_id(id));
            let id = if let Some(previous) = previous {
                previous.to_string()
            } else {
                generate_host_uuid()?
            };
            secrets::save_secret(host_slot, &id)?;
            id
        }
    };

    if let Some(existing) = existing {
        if existing.client_id != "dynamic_agent_client" {
            let updated = RegisteredOAuthClient {
                issuer: normalized_issuer,
                client_id: existing.client_id,
                ext_agent_host_id,
                registered_at_secs: existing.registered_at_secs,
            };
            if updated.ext_agent_host_id != existing.ext_agent_host_id {
                save_registered_client(&updated)?;
            }
            return Ok(updated);
        }
    }

    // OpenAI's OSS flow does not use a separate /oauth/register endpoint.
    // First-time registration happens in the browser authorization request;
    // OpenAI returns the issued client_id to the loopback callback.
    Ok(RegisteredOAuthClient {
        issuer: normalized_issuer,
        client_id: "dynamic_agent_client".into(),
        ext_agent_host_id,
        registered_at_secs: 0,
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_jwks(jwks_uri: &str, expected_issuer: &str) -> Result<JwksDocument, String> {
    validate_oauth_endpoint_url(jwks_uri, expected_issuer)?;
    let agent = oauth_http_agent();
    let resp = agent
        .get(jwks_uri)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| format!("Failed fetching JWKS: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .into_body()
        .read_to_string()
        .map_err(|e| format!("Failed reading JWKS body: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("JWKS endpoint returned HTTP {status}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("Invalid JWKS JSON: {e}"))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn exchange_code_for_session(
    discovery: &OidcDiscovery,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    expected_nonce: Option<&str>,
    now_secs: i64,
) -> Result<OpenAiOAuthSession, String> {
    validate_oauth_endpoint_url(&discovery.token_endpoint, &discovery.issuer)?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("code_verifier", code_verifier),
        ("resource", OPENAI_SIWC_RESOURCE),
    ];
    let agent = oauth_http_agent();
    let resp = agent
        .post(&discovery.token_endpoint)
        .header("Accept", "application/json")
        .send_form(form)
        .map_err(|e| secrets::redact_secrets(&format!("OAuth token exchange failed: {e}"), &[code_verifier]))?;
    let status = resp.status().as_u16();
    let text = resp
        .into_body()
        .read_to_string()
        .map_err(|e| format!("Failed reading token response: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "OAuth token exchange rejected (HTTP {status}): {}",
            map_siwc_error(&text, &[code_verifier])
        ));
    }

    let v: J = serde_json::from_str(&text)
        .map_err(|e| format!("Invalid OAuth token response JSON: {e}"))?;
    let access_token = v
        .get("access_token")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "OAuth token response missing 'access_token'.".to_string())?
        .to_string();
    let refresh_token = v
        .get("refresh_token")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let id_token = v
        .get("id_token")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_in = v.get("expires_in").and_then(|n| n.as_i64()).unwrap_or(3600);
    let scope = v
        .get("scope")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();

    let id_str = id_token.as_deref().ok_or_else(|| {
        "OAuth token response did not include an OIDC id_token for identity verification.".to_string()
    })?;
    let jwks = fetch_jwks(&discovery.jwks_uri, &discovery.issuer)?;
    let verified_claims = verify_id_token(
        id_str,
        &jwks,
        &discovery.issuer,
        client_id,
        expected_nonce,
        now_secs,
    )
    .map_err(|e| secrets::redact_secrets(&e, &[&access_token]))?;

    check_siwc_scope(&scope, Some(&verified_claims))?;
    let final_scope = if scope.trim().is_empty() {
        verified_claims.scopes.join(" ")
    } else {
        scope
    };

    let session = OpenAiOAuthSession {
        issuer: discovery.issuer.clone(),
        client_id: client_id.to_string(),
        access_token,
        refresh_token,
        id_token,
        expires_at_epoch_secs: now_secs.saturating_add(expires_in.max(60)),
        scope: final_scope,
        subject: (!verified_claims.subject.is_empty()).then_some(verified_claims.subject),
        email: verified_claims.email,
        account_plan: verified_claims.account_plan,
    };
    save_openai_session(&session)?;
    Ok(session)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn refresh_openai_session_with_discovery(
    discovery: &OidcDiscovery,
    current: &OpenAiOAuthSession,
    now_secs: i64,
) -> Result<OpenAiOAuthSession, String> {
    let rt = current.refresh_token.as_deref().ok_or_else(|| {
        "ChatGPT session expired and no refresh token is available. Please sign in again."
            .to_string()
    })?;
    validate_oauth_endpoint_url(&discovery.token_endpoint, &discovery.issuer)?;
    let agent = oauth_http_agent();
    let resp = agent
        .post(&discovery.token_endpoint)
        .header("Accept", "application/json")
        .send_form([
            ("grant_type", "refresh_token"),
            ("refresh_token", rt),
            ("client_id", current.client_id.as_str()),
            ("resource", OPENAI_SIWC_RESOURCE),
        ])
        .map_err(|e| {
            secrets::redact_secrets(&format!("OAuth token refresh request failed: {e}"), &[rt])
        })?;
    let status = resp.status().as_u16();
    let text = resp
        .into_body()
        .read_to_string()
        .map_err(|e| format!("Failed reading OAuth refresh response: {e}"))?;
    if !(200..300).contains(&status) {
        if status == 400 || status == 401 || text.contains("invalid_grant") {
            let _ = clear_openai_session();
        }
        return Err(format!(
            "ChatGPT session refresh failed (HTTP {status}): {}. Please sign in again.",
            map_siwc_error(&text, &current.secrets_slice())
        ));
    }

    let v: J = serde_json::from_str(&text)
        .map_err(|e| format!("Invalid OAuth refresh JSON: {e}"))?;
    let access_token = v
        .get("access_token")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "OAuth refresh response missing 'access_token'.".to_string())?
        .to_string();
    let new_refresh = v
        .get("refresh_token")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| current.refresh_token.clone());
    let new_id_token = v
        .get("id_token")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| current.id_token.clone());
    let expires_in = v.get("expires_in").and_then(|n| n.as_i64()).unwrap_or(3600);
    let new_scope = v
        .get("scope")
        .and_then(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| current.scope.clone());

    let mut updated = current.clone();
    updated.access_token = access_token;
    updated.refresh_token = new_refresh;
    updated.expires_at_epoch_secs = now_secs.saturating_add(expires_in.max(60));
    updated.scope = new_scope;

    if let Some(id_str) = v.get("id_token").and_then(|s| s.as_str()).filter(|s| !s.trim().is_empty()) {
        let jwks = fetch_jwks(&discovery.jwks_uri, &discovery.issuer)?;
        let claims = verify_id_token(
            id_str,
            &jwks,
            &discovery.issuer,
            &current.client_id,
            None,
            now_secs,
        )?;
        updated.subject = (!claims.subject.is_empty()).then_some(claims.subject).or(updated.subject);
        updated.email = claims.email.or(updated.email);
        updated.account_plan = claims.account_plan.or(updated.account_plan);
    }
    updated.id_token = new_id_token;
    check_siwc_scope(&updated.scope, None)?;
    save_openai_session(&updated)?;
    Ok(updated)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn ensure_valid_access_token() -> Result<OpenAiOAuthSession, String> {
    let now = now_epoch_secs();
    let Some(initial) = load_openai_session() else {
        return Err(
            "Not signed in with ChatGPT. Open AI Settings -> Accounts & OAuth to sign in. (Never falls back to paid API key billing.)"
                .into(),
        );
    };
    if !initial.is_expired_or_expiring(now, DEFAULT_EXPIRY_LEEWAY_SECS) {
        check_siwc_scope(&initial.scope, None)?;
        return Ok(initial);
    }

    let _guard = REFRESH_MUTEX
        .lock()
        .map_err(|_| "OAuth refresh lock poisoned.".to_string())?;
    let now_after_lock = now_epoch_secs();
    let Some(latest) = load_openai_session() else {
        return Err("ChatGPT session was cleared or revoked; please sign in again.".into());
    };
    if !latest.is_expired_or_expiring(now_after_lock, DEFAULT_EXPIRY_LEEWAY_SECS) {
        check_siwc_scope(&latest.scope, None)?;
        return Ok(latest);
    }
    let issuer = if latest.issuer.trim().is_empty() {
        OPENAI_ISSUER.to_string()
    } else {
        latest.issuer.clone()
    };
    let discovery = fetch_oidc_discovery(&issuer)?;
    refresh_openai_session_with_discovery(&discovery, &latest, now_after_lock)
}

#[cfg(target_arch = "wasm32")]
pub fn ensure_valid_access_token() -> Result<OpenAiOAuthSession, String> {
    Err("ChatGPT OAuth token use/refresh requires native desktop or mobile builds.".into())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn revoke_and_sign_out_with_discovery(discovery: Option<&OidcDiscovery>) -> Result<(), String> {
    let session = load_openai_session();
    if let Some(sess) = session.as_ref() {
        let rev_ep = discovery
            .and_then(|d| d.revocation_endpoint.clone())
            .or_else(|| {
                fetch_oidc_discovery(&sess.issuer)
                    .ok()
                    .and_then(|d| d.revocation_endpoint)
            });
        if let Some(endpoint) = rev_ep {
            if validate_oauth_endpoint_url(&endpoint, &sess.issuer).is_ok() {
                let agent = oauth_http_agent();
                if let Some(rt) = sess.refresh_token.as_deref() {
                    let _ = agent.post(&endpoint).send_form([
                        ("token", rt),
                        ("token_type_hint", "refresh_token"),
                        ("client_id", sess.client_id.as_str()),
                    ]);
                }
                let _ = agent.post(&endpoint).send_form([
                    ("token", sess.access_token.as_str()),
                    ("token_type_hint", "access_token"),
                    ("client_id", sess.client_id.as_str()),
                ]);
            }
        }
    }
    clear_openai_session()
}

pub fn sign_out_openai() -> Result<(), String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        revoke_and_sign_out_with_discovery(None)
    }
    #[cfg(target_arch = "wasm32")]
    {
        clear_openai_session()
    }
}

pub fn map_siwc_error(body: &str, extra_secrets: &[&str]) -> String {
    if let Ok(v) = serde_json::from_str::<J>(body) {
        let code = v
            .get("error")
            .and_then(|e| e.as_str().or_else(|| e.pointer("/code").and_then(|s| s.as_str())))
            .unwrap_or("");
        let msg = v
            .get("error_description")
            .or_else(|| v.pointer("/error/message"))
            .or_else(|| v.get("message"))
            .and_then(|s| s.as_str())
            .unwrap_or("");
        let friendly = match code {
            "insufficient_scope" => "ChatGPT account did not grant 'chatgpt.tokens.use.direct' scope.",
            "subscription_required" | "chatgpt_subscription_required" => {
                "An active ChatGPT subscription is required for Sign in with ChatGPT model access."
            }
            "invalid_grant" => "ChatGPT authorization or refresh token expired or was revoked. Please sign in again.",
            "access_denied" => "Authorization canceled or denied in browser.",
            _ => "",
        };
        if !friendly.is_empty() {
            return secrets::redact_secrets(friendly, extra_secrets);
        }
        if !msg.trim().is_empty() {
            return secrets::redact_secrets(msg.trim(), extra_secrets);
        }
    }
    let clean = body.trim();
    if clean.is_empty() {
        "OAuth error response".into()
    } else {
        secrets::redact_secrets(&clean.chars().take(240).collect::<String>(), extra_secrets)
    }
}

// ---------------------------------------------------------------------------
// Interactive Native / iOS OAuth Flow Coordinator
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthUiProgress {
    WaitingBrowser(String),
    Success(String),
    Error(String),
    Canceled,
}

pub struct OAuthUiState {
    pub in_progress: bool,
    pub status_message: Option<String>,
    pub last_error: Option<String>,
    pub authorize_url: Option<String>,
    cancel_flag: Option<Arc<AtomicBool>>,
    #[cfg(not(target_arch = "wasm32"))]
    rx: Option<std::sync::mpsc::Receiver<OAuthUiProgress>>,
}

impl Default for OAuthUiState {
    fn default() -> Self {
        Self {
            in_progress: false,
            status_message: None,
            last_error: None,
            authorize_url: None,
            cancel_flag: None,
            #[cfg(not(target_arch = "wasm32"))]
            rx: None,
        }
    }
}

impl OAuthUiState {
    pub fn cancel(&mut self) {
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
        #[cfg(target_os = "ios")]
        rustudio_core::ios_ffi::dismiss_auth_session();
        self.in_progress = false;
        self.authorize_url = None;
        self.status_message = Some("ChatGPT sign-in canceled.".into());
    }

    pub fn poll(&mut self) -> Option<OAuthUiProgress> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let rx = self.rx.as_ref()?;
            let mut last_evt = None;
            while let Ok(evt) = rx.try_recv() {
                match &evt {
                    OAuthUiProgress::WaitingBrowser(url) => {
                        self.authorize_url = Some(url.clone());
                        self.status_message = Some("Waiting for sign-in in browser...".into());
                    }
                    OAuthUiProgress::Success(msg) => {
                        self.in_progress = false;
                        self.authorize_url = None;
                        self.last_error = None;
                        self.status_message = Some(msg.clone());
                        self.cancel_flag = None;
                    }
                    OAuthUiProgress::Error(err) => {
                        self.in_progress = false;
                        self.authorize_url = None;
                        self.last_error = Some(err.clone());
                        self.status_message = None;
                        self.cancel_flag = None;
                    }
                    OAuthUiProgress::Canceled => {
                        self.in_progress = false;
                        self.authorize_url = None;
                        self.status_message = Some("ChatGPT sign-in canceled.".into());
                        self.cancel_flag = None;
                    }
                }
                last_evt = Some(evt);
            }
            if !self.in_progress {
                self.rx = None;
            }
            last_evt
        }
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
    }

    pub fn start_openai_signin(&mut self) {
        self.cancel();
        self.last_error = None;

        #[cfg(target_arch = "wasm32")]
        {
            self.last_error = Some(
                "Sign in with ChatGPT loopback PKCE requires the native desktop or mobile Rustudio app."
                    .into(),
            );
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_worker = Arc::clone(&cancel);
            let (tx, rx) = std::sync::mpsc::channel();
            self.in_progress = true;
            self.cancel_flag = Some(cancel);
            self.rx = Some(rx);
            self.status_message = Some("Connecting to OpenAI OAuth...".into());

            std::thread::spawn(move || {
                let res = run_native_pkce_flow(OPENAI_ISSUER, cancel_worker, &tx);
                match res {
                    Ok(sess) => {
                        let _ = tx.send(OAuthUiProgress::Success(format!(
                            "Signed in as {}",
                            sess.account_summary()
                        )));
                    }
                    Err(err) if err == "__canceled__" => {
                        let _ = tx.send(OAuthUiProgress::Canceled);
                    }
                    Err(err) => {
                        let _ = tx.send(OAuthUiProgress::Error(err));
                    }
                }
            });
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn run_native_pkce_flow(
    issuer: &str,
    cancel: Arc<AtomicBool>,
    tx: &std::sync::mpsc::Sender<OAuthUiProgress>,
) -> Result<OpenAiOAuthSession, String> {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    if cancel.load(Ordering::Relaxed) {
        return Err("__canceled__".into());
    }
    let discovery = fetch_oidc_discovery(issuer)?;
    if cancel.load(Ordering::Relaxed) {
        return Err("__canceled__".into());
    }
    let client = ensure_registered_client(issuer, &discovery)?;
    let previous_session = load_openai_session()
        .filter(|session| session.client_id == client.client_id);

    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("Failed binding loopback OAuth callback listener: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed reading loopback listener port: {e}"))?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Failed setting callback listener non-blocking: {e}"))?;

    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let challenge = build_agent_auth_challenge(
        &discovery,
        &client.client_id,
        &redirect_uri,
        &client.ext_agent_host_id,
        previous_session.as_ref().and_then(|session| session.id_token.as_deref()),
        previous_session.as_ref().and_then(|session| session.email.as_deref()),
    )?;
    let _ = tx.send(OAuthUiProgress::WaitingBrowser(challenge.authorize_url.clone()));

    #[cfg(target_os = "ios")]
    rustudio_core::ios_ffi::open_auth_session(&challenge.authorize_url);
    #[cfg(not(target_os = "ios"))]
    let _ = rustudio_core::platform::open_url(&challenge.authorize_url);

    let deadline = rustudio_core::time::Instant::now() + std::time::Duration::from_secs(180);
    let callback_target: String = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("__canceled__".into());
        }
        if rustudio_core::time::Instant::now() >= deadline {
            return Err("Timed out waiting for ChatGPT OAuth browser callback (180s).".into());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                if target == "/favicon.ico" {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n");
                    continue;
                }
                let html = "<!doctype html><html><body style='font-family:sans-serif;text-align:center;padding:48px'><h2>Rustudio Authentication</h2><p>You can close this browser window and return to Rustudio.</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                break target.to_string();
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
            Err(e) => return Err(format!("OAuth callback accept error: {e}")),
        }
    };

    #[cfg(target_os = "ios")]
    rustudio_core::ios_ffi::dismiss_auth_session();

    let callback = validate_callback_details(&callback_target, &redirect_uri, &challenge.state)?;
    let issued_client_id = resolve_issued_client_id(
        &client.client_id,
        callback.client_id.as_deref(),
    )?;
    let registered = RegisteredOAuthClient {
        issuer: discovery.issuer.clone(),
        client_id: issued_client_id.clone(),
        ext_agent_host_id: client.ext_agent_host_id.clone(),
        registered_at_secs: if client.client_id == "dynamic_agent_client" { now_epoch_secs() } else { client.registered_at_secs },
    };
    save_registered_client(&registered)?;
    exchange_code_for_session(
        &discovery,
        &issued_client_id,
        &callback.code,
        &redirect_uri,
        &challenge.code_verifier,
        Some(&challenge.nonce),
        now_epoch_secs(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn make_es256_jwt(
        kid: &str,
        payload: &J,
        pair: &ring::signature::EcdsaKeyPair,
    ) -> String {
        let header = json!({
            "alg": "ES256",
            "typ": "JWT",
            "kid": kid
        });
        let h_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        let signing_input = format!("{h_b64}.{p_b64}");
        let rng = ring::rand::SystemRandom::new();
        let sig = pair.sign(&rng, signing_input.as_bytes()).unwrap();
        let s_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        format!("{signing_input}.{s_b64}")
    }

    fn es256_jwk_from_public(kid: &str, pub_bytes: &[u8]) -> JwkKey {
        assert_eq!(pub_bytes.len(), 65);
        assert_eq!(pub_bytes[0], 0x04);
        JwkKey {
            kty: "EC".into(),
            kid: Some(kid.into()),
            alg: Some("ES256".into()),
            crv: Some("P-256".into()),
            x: Some(URL_SAFE_NO_PAD.encode(&pub_bytes[1..33])),
            y: Some(URL_SAFE_NO_PAD.encode(&pub_bytes[33..65])),
            ..Default::default()
        }
    }

    #[test]
    fn pkce_s256_and_authorize_url_validation() {
        // RFC 7636 Appendix B test vector check
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_s256_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );

        let disc = OidcDiscovery {
            issuer: OPENAI_ISSUER.into(),
            authorization_endpoint: "https://auth.openai.com/oauth/authorize".into(),
            token_endpoint: "https://auth.openai.com/oauth/token".into(),
            jwks_uri: "https://auth.openai.com/.well-known/jwks.json".into(),
            revocation_endpoint: None,
            registration_endpoint: None,
        };
        let ch = build_agent_auth_challenge(
            &disc,
            "dynamic_agent_client",
            "http://127.0.0.1:45123/auth/callback",
            "urn:uuid:12345678-1234-4234-8234-123456789abc",
            None,
            None,
        )
        .unwrap();
        let url = url::Url::parse(&ch.authorize_url).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query.get("client_id").map(String::as_str), Some("dynamic_agent_client"));
        assert_eq!(query.get("agent_name_hint").map(String::as_str), Some("Rustudio"));
        assert_eq!(query.get("ext_agent_host_id").map(String::as_str), Some("urn:uuid:12345678-1234-4234-8234-123456789abc"));
        assert_eq!(query.get("resource").map(String::as_str), Some(OPENAI_SIWC_RESOURCE));
        assert!(query.get("scope").unwrap().contains("chatgpt.tokens.use.direct"));
        assert!(query.get("scope").unwrap().contains("resource.invoke"));
        assert_eq!(ch.code_challenge, pkce_s256_challenge(&ch.code_verifier));

        let returning = build_agent_auth_challenge(
            &disc,
            "oaiapp_issued",
            "http://127.0.0.1:45123/auth/callback",
            "urn:uuid:12345678-1234-4234-8234-123456789abc",
            Some("old-id-token"),
            Some("person@example.com"),
        )
        .unwrap();
        assert!(returning.authorize_url.contains("id_token_hint=old-id-token"));
        assert!(returning.authorize_url.contains("login_hint=person%40example.com"));
        assert!(!returning.authorize_url.contains("agent_name_hint"));

        assert!(build_auth_challenge(&disc, "client_123", "https://evil.example/cb").is_err());
        assert!(build_auth_challenge(&disc, "client_123", "http://127.0.0.1:45123/wrong").is_err());
        assert!(build_auth_challenge(&disc, "client_123", "http://localhost:45123/auth/callback").is_err());
    }

    #[test]
    fn callback_validation_protects_against_csrf_and_errors() {
        let redirect = "http://127.0.0.1:51234/auth/callback";
        let callback = validate_callback_details(
            "/auth/callback?code=auth_code_99&state=state_abc&client_id=oaiapp_issued&scope=openid+resource.invoke",
            redirect,
            "state_abc",
        )
        .unwrap();
        assert_eq!(callback.code, "auth_code_99");
        assert_eq!(callback.client_id.as_deref(), Some("oaiapp_issued"));
        assert_eq!(callback.scope.as_deref(), Some("openid resource.invoke"));

        // State mismatch triggers CSRF rejection
        let err = validate_callback_request(
            "/auth/callback?code=auth_code_99&state=forged",
            redirect,
            "state_abc",
        )
        .unwrap_err();
        assert!(err.contains("CSRF"));

        // Wrong path rejected
        assert!(validate_callback_request(
            "/wrong?code=auth_code_99&state=state_abc",
            redirect,
            "state_abc"
        )
        .is_err());

        // Provider error mapped cleanly
        let denied = validate_callback_request(
            "/auth/callback?error=access_denied&error_description=User+declined",
            redirect,
            "state_abc",
        )
        .unwrap_err();
        assert!(denied.contains("access_denied"));
    }

    #[test]
    fn first_registration_requires_the_callback_issued_client_id() {
        assert_eq!(
            resolve_issued_client_id("dynamic_agent_client", Some("oaiapp_issued")).unwrap(),
            "oaiapp_issued"
        );
        assert!(resolve_issued_client_id("dynamic_agent_client", None).is_err());
        assert!(resolve_issued_client_id("dynamic_agent_client", Some("dynamic_agent_client")).is_err());
    }

    #[test]
    fn returning_registration_reuses_saved_client_id_and_rejects_mismatch() {
        assert_eq!(
            resolve_issued_client_id("oaiapp_saved", None).unwrap(),
            "oaiapp_saved"
        );
        assert_eq!(
            resolve_issued_client_id("oaiapp_saved", Some("oaiapp_saved")).unwrap(),
            "oaiapp_saved"
        );
        assert!(resolve_issued_client_id("oaiapp_saved", Some("oaiapp_other")).is_err());
    }

    #[test]
    fn host_id_validation_accepts_supported_formats_and_rejects_legacy_values() {
        assert!(is_supported_host_id("urn:uuid:123e4567-e89b-42d3-a456-426614174000"));
        assert!(is_supported_host_id("urn:ietf:params:oauth:jwk-thumbprint:abc123"));
        assert!(is_supported_host_id("did:key:z6MkTest"));
        assert!(!is_supported_host_id("base64-random-host-id"));
        assert!(!is_supported_host_id("urn:uuid:not-a-uuid"));
    }

    #[test]
    fn openai_host_identifier_is_a_stable_uuidv4_urn() {
        let first = generate_host_uuid().unwrap();
        let second = generate_host_uuid().unwrap();
        assert!(first.starts_with("urn:uuid:"));
        assert_eq!(first.len(), "urn:uuid:xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".len());
        assert_ne!(first, second);
        assert_eq!(first.as_bytes()[23], b'4');
    }

    #[test]
    fn first_time_registration_does_not_call_an_undocumented_registration_endpoint() {
        let disc = OidcDiscovery {
            issuer: OPENAI_ISSUER.into(),
            authorization_endpoint: "https://auth.openai.com/api/accounts/authorize".into(),
            token_endpoint: "https://auth.openai.com/api/accounts/oauth/token".into(),
            jwks_uri: "https://auth.openai.com/.well-known/jwks.json".into(),
            revocation_endpoint: None,
            registration_endpoint: None,
        };
        let client = ensure_registered_client(OPENAI_ISSUER, &disc).unwrap();
        assert_eq!(client.client_id, "dynamic_agent_client");
        assert!(client.ext_agent_host_id.starts_with("urn:uuid:"));
        let again = ensure_registered_client(OPENAI_ISSUER, &disc).unwrap();
        assert_eq!(client.ext_agent_host_id, again.ext_agent_host_id);
    }

    #[test]
    fn verify_id_token_es256_valid_tampered_expired_and_nonce_checks() {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &rng,
        )
        .unwrap();
        let pair = ring::signature::EcdsaKeyPair::from_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8.as_ref(),
            &rng,
        )
        .unwrap();
        use ring::signature::KeyPair;
        let jwk = es256_jwk_from_public("k1", pair.public_key().as_ref());
        let jwks = JwksDocument { keys: vec![jwk] };

        let now = 1_750_000_000i64;
        let payload = json!({
            "iss": OPENAI_ISSUER,
            "aud": "client_test",
            "sub": "user_42",
            "email": "dev@example.com",
            "exp": now + 600,
            "nonce": "nonce_ok",
            "https://api.openai.com/auth": { "chatgpt_plan_type": "plus" }
        });
        let jwt = make_es256_jwt("k1", &payload, &pair);
        let claims = verify_id_token(
            &jwt,
            &jwks,
            OPENAI_ISSUER,
            "client_test",
            Some("nonce_ok"),
            now,
        )
        .unwrap();
        assert_eq!(claims.subject, "user_42");
        assert_eq!(claims.email.as_deref(), Some("dev@example.com"));
        assert_eq!(claims.account_plan.as_deref(), Some("plus"));

        // Nonce mismatch
        assert!(verify_id_token(
            &jwt,
            &jwks,
            OPENAI_ISSUER,
            "client_test",
            Some("wrong_nonce"),
            now,
        )
        .is_err());

        // Audience mismatch
        assert!(verify_id_token(
            &jwt,
            &jwks,
            OPENAI_ISSUER,
            "other_client",
            Some("nonce_ok"),
            now,
        )
        .is_err());

        // Expired token
        assert!(verify_id_token(
            &jwt,
            &jwks,
            OPENAI_ISSUER,
            "client_test",
            Some("nonce_ok"),
            now + 5000,
        )
        .is_err());

        // Tampered payload fails signature
        let mut split: Vec<String> = jwt.split('.').map(str::to_string).collect();
        split[1] = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "iss": OPENAI_ISSUER,
                "aud": "client_test",
                "sub": "attacker",
                "exp": now + 600,
                "nonce": "nonce_ok"
            }))
            .unwrap(),
        );
        assert!(verify_id_token(
            &split.join("."),
            &jwks,
            OPENAI_ISSUER,
            "client_test",
            Some("nonce_ok"),
            now,
        )
        .is_err());

        // Reject alg=none
        let none_hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let none_tok = format!("{none_hdr}.{}.", split[1]);
        assert!(verify_id_token(&none_tok, &jwks, OPENAI_ISSUER, "client_test", None, now).is_err());
    }

    #[test]
    fn anthropic_consumer_oauth_is_explicitly_blocked_by_policy() {
        let status = AnthropicAuthStatus::current();
        assert!(!status.consumer_oauth_supported);
        let err = status.attempt_consumer_oauth().unwrap_err();
        assert!(err.contains("legal-and-compliance"));
        assert!(err.contains("API Key"));
    }

    #[test]
    fn mock_siwc_end_to_end_login_refresh_and_revocation() {
        secrets::clear_test_secrets();
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &rng,
        )
        .unwrap();
        let pair = Arc::new(
            ring::signature::EcdsaKeyPair::from_pkcs8(
                &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
                pkcs8.as_ref(),
                &rng,
            )
            .unwrap(),
        );
        use ring::signature::KeyPair;
        let jwk = es256_jwk_from_public("mock-k1", pair.public_key().as_ref());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let issuer = format!("http://127.0.0.1:{}", addr.port());
        let issuer_srv = issuer.clone();
        let pair_srv = Arc::clone(&pair);
        let jwk_val = json!({
            "keys": [{
                "kty": jwk.kty,
                "kid": jwk.kid,
                "alg": jwk.alg,
                "crv": jwk.crv,
                "x": jwk.x,
                "y": jwk.y,
            }]
        });

        let expected_nonce = Arc::new(Mutex::new(String::new()));
        let expected_nonce_srv = Arc::clone(&expected_nonce);
        let revoked_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let revoked_hits_srv = Arc::clone(&revoked_hits);

        let srv_handle = std::thread::spawn(move || {
            for _ in 0..7 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let mut n = stream.read(&mut buf).unwrap_or(0);
                // Headers and body may arrive in separate TCP segments: keep reading until
                // the declared Content-Length has been received.
                loop {
                    let so_far = String::from_utf8_lossy(&buf[..n]).to_string();
                    let Some((head, body)) = so_far.split_once("\r\n\r\n") else {
                        match stream.read(&mut buf[n..]) {
                            Ok(m) if m > 0 => {
                                n += m;
                                continue;
                            }
                            _ => break,
                        }
                    };
                    let want = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if body.len() >= want {
                        break;
                    }
                    match stream.read(&mut buf[n..]) {
                        Ok(m) if m > 0 => n += m,
                        _ => break,
                    }
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let path = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body_part = raw.split("\r\n\r\n").nth(1).unwrap_or("");

                let (status, json_body) = match path {
                    "/.well-known/openid-configuration" => (
                        "200 OK",
                        json!({
                            "issuer": issuer_srv,
                            "authorization_endpoint": format!("{issuer_srv}/oauth/authorize"),
                            "token_endpoint": format!("{issuer_srv}/oauth/token"),
                            "jwks_uri": format!("{issuer_srv}/jwks.json"),
                            "revocation_endpoint": format!("{issuer_srv}/oauth/revoke"),
                            "registration_endpoint": format!("{issuer_srv}/oauth/register"),
                        })
                        .to_string(),
                    ),
                    "/oauth/register" => (
                        "201 Created",
                        json!({ "client_id": "dyn_client_1" }).to_string(),
                    ),
                    "/jwks.json" => ("200 OK", jwk_val.to_string()),
                    "/oauth/token" if body_part.contains("grant_type=authorization_code") => {
                        let nonce = expected_nonce_srv.lock().unwrap().clone();
                        let now = now_epoch_secs();
                        let id_tok = make_es256_jwt(
                            "mock-k1",
                            &json!({
                                "iss": issuer_srv,
                                "aud": "dyn_client_1",
                                "sub": "user_mock_1",
                                "email": "alice@example.com",
                                "exp": now + 600,
                                "nonce": nonce,
                                "https://api.openai.com/auth": { "chatgpt_plan_type": "pro" }
                            }),
                            &pair_srv,
                        );
                        (
                            "200 OK",
                            json!({
                                "access_token": "acc_token_1",
                                "refresh_token": "ref_token_1",
                                "id_token": id_tok,
                                "expires_in": 3600,
                                "scope": OPENAI_SIWC_SCOPES,
                            })
                            .to_string(),
                        )
                    }
                    "/oauth/token" if body_part.contains("grant_type=refresh_token") => (
                        "200 OK",
                        json!({
                            "access_token": "acc_token_2",
                            "refresh_token": "ref_token_2",
                            "expires_in": 3600,
                            "scope": OPENAI_SIWC_SCOPES,
                        })
                        .to_string(),
                    ),
                    "/oauth/revoke" => {
                        revoked_hits_srv.fetch_add(1, Ordering::Relaxed);
                        ("200 OK", "{}".into())
                    }
                    _ => ("404 Not Found", "{}".into()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                    json_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let disc = fetch_oidc_discovery(&issuer).unwrap();
        let client = ensure_registered_client(&issuer, &disc).unwrap();
        assert_eq!(client.client_id, "dyn_client_1");

        let ch = build_auth_challenge(&disc, &client.client_id, "http://127.0.0.1:4444/auth/callback")
            .unwrap();
        *expected_nonce.lock().unwrap() = ch.nonce.clone();

        let session = exchange_code_for_session(
            &disc,
            &client.client_id,
            "code_xyz",
            &ch.redirect_uri,
            &ch.code_verifier,
            Some(&ch.nonce),
            now_epoch_secs(),
        )
        .unwrap();
        assert_eq!(session.access_token, "acc_token_1");
        assert_eq!(session.email.as_deref(), Some("alice@example.com"));
        assert!(load_openai_session().is_some());

        let refreshed =
            refresh_openai_session_with_discovery(&disc, &session, now_epoch_secs()).unwrap();
        assert_eq!(refreshed.access_token, "acc_token_2");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("ref_token_2"));

        // Missing scope check rejects cleanly
        assert!(check_siwc_scope("openid profile", None).is_err());

        revoke_and_sign_out_with_discovery(Some(&disc)).unwrap();
        assert!(load_openai_session().is_none());

        let _ = srv_handle.join();
        assert_eq!(revoked_hits.load(Ordering::Relaxed), 2);
    }
}
