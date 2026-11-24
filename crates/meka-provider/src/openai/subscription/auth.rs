//! Decoders for the JWT `id_token` returned by `auth.openai.com`.
//!
//! Two values are read:
//! - `chatgpt_account_id`, sent on every Codex request as the `ChatGPT-Account-ID` header (required
//!   for subscription auth).
//! - The `exp` claim from the `access_token`, used to schedule refresh before the token expires.
//!
//! The id_token's payload nests ChatGPT-specific claims under the namespaced key
//! `https://api.openai.com/auth`, matching Codex's own parsing in
//! `codex-rs/login/src/token_data.rs`.
//!
//! No signature verification: the auth server's TLS handshake provides integrity for the
//! in-transit token, and the API server validates the token on every request. Local validation
//! would only catch tampering by a process that already has full access to this one's memory.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use meka_base::error::{MekaError, Result};
use serde::Deserialize;

/// Pull `chatgpt_account_id` out of an OpenAI id_token JWT. Returns `None` when the claim is absent
/// (e.g. for a free-tier account with no workspace); the caller decides whether absence is fatal.
pub(super) fn extract_account_id(id_token: &str) -> Result<Option<String>> {
    let claims: IdClaims = decode_jwt_payload(id_token)?;
    Ok(claims.auth.and_then(|auth| auth.chatgpt_account_id))
}

/// Pull the `exp` (expiration) claim out of any JWT (access_token or id_token). Value is unix epoch
/// seconds. Returns `None` if the claim is missing.
pub(super) fn extract_expiration_seconds(jwt: &str) -> Result<Option<i64>> {
    let claims: StandardClaims = decode_jwt_payload(jwt)?;
    Ok(claims.exp)
}

#[derive(Deserialize)]
struct IdClaims {
    #[serde(rename = "https://api.openai.com/auth", default)]
    auth: Option<AuthClaims>,
}

#[derive(Deserialize)]
struct AuthClaims {
    #[serde(default)]
    chatgpt_account_id: Option<String>,
}

#[derive(Deserialize)]
struct StandardClaims {
    #[serde(default)]
    exp: Option<i64>,
}

fn decode_jwt_payload<T: serde::de::DeserializeOwned>(jwt: &str) -> Result<T> {
    // JWT format: header.payload.signature, three non-empty parts.
    let mut parts = jwt.split('.');
    let payload = match (parts.next(), parts.next(), parts.next()) {
        (Some(header), Some(payload), Some(signature))
            if !header.is_empty() && !payload.is_empty() && !signature.is_empty() =>
        {
            payload
        }
        _ => {
            return Err(MekaError::Provider(
                "id_token is not a well-formed JWT".to_string(),
            ));
        }
    };

    let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|error| {
        MekaError::Provider(format!("failed to decode the id_token's base64: {error}"))
    })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        MekaError::Provider(format!("failed to decode the id_token's JSON: {error}"))
    })
}

#[cfg(test)]
mod tests;
