//! Bearer API keys → principals.

use std::fmt::Write as _;

use axum::extract::{Request, State};
use axum::http::header::AUTHORIZATION;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use fc_core::config::Config;
use fc_core::{ErrorCode, FcError, PrincipalId};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{ApiError, AppState};

/// Maps presented API keys to principals. Only key hashes are held.
#[derive(Debug)]
pub struct Authenticator {
    keys: Vec<(String, PrincipalId)>,
}

fn sha256_hex(input: &[u8]) -> String {
    Sha256::digest(input)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

impl Authenticator {
    /// Build from `server.api_keys`.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            keys: config
                .server
                .api_keys
                .iter()
                .map(|k| {
                    (
                        k.key_sha256.to_ascii_lowercase(),
                        PrincipalId::new(k.principal.clone()),
                    )
                })
                .collect(),
        }
    }

    /// Whether authentication is disabled (no keys; only valid under the `local` profile).
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.keys.is_empty()
    }

    /// Resolve an `Authorization` header value to a principal.
    ///
    /// # Errors
    /// `UNAUTHORIZED` for a missing, malformed or unknown key.
    pub fn authenticate(&self, header: Option<&str>) -> Result<PrincipalId, FcError> {
        if self.is_open() {
            return Ok(PrincipalId::local());
        }
        let unauthorized = || FcError::new(ErrorCode::Unauthorized, "Unauthorized: Invalid token");
        let token = header
            .and_then(|h| {
                h.strip_prefix("Bearer ")
                    .or_else(|| h.strip_prefix("bearer "))
            })
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(unauthorized)?;
        let presented = sha256_hex(token.as_bytes());
        // Compare against every key in constant time; never exit early on a match.
        let mut matched: Option<&PrincipalId> = None;
        for (hash, principal) in &self.keys {
            if bool::from(hash.as_bytes().ct_eq(presented.as_bytes())) {
                matched = Some(principal);
            }
        }
        matched.cloned().ok_or_else(unauthorized)
    }
}

/// Middleware: authenticate, rate-limit, and attach the principal to the request.
pub async fn require_principal(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let header = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let principal = match state.auth.authenticate(header) {
        Ok(p) => p,
        Err(e) => return ApiError(e).into_response(),
    };
    if !state
        .limiter
        .allow(principal.as_str(), state.clock.instant())
    {
        return ApiError(FcError::new(ErrorCode::RateLimited, "Rate limit exceeded"))
            .into_response();
    }
    request.extensions_mut().insert(principal);
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::config::ApiKeyConfig;

    fn config_with(keys: &[(&str, &str)]) -> Config {
        let mut c = Config::default();
        c.server.api_keys = keys
            .iter()
            .map(|(principal, raw)| ApiKeyConfig {
                principal: (*principal).into(),
                key_sha256: sha256_hex(raw.as_bytes()),
            })
            .collect();
        c
    }

    #[test]
    fn open_mode_uses_the_local_principal() {
        let auth = Authenticator::from_config(&Config::default());
        assert_eq!(auth.authenticate(None).unwrap(), PrincipalId::local());
    }

    #[test]
    fn keys_map_to_principals_and_bad_keys_are_rejected() {
        let auth =
            Authenticator::from_config(&config_with(&[("alice", "fc-alice"), ("bob", "fc-bob")]));
        assert_eq!(
            auth.authenticate(Some("Bearer fc-alice")).unwrap().as_str(),
            "alice"
        );
        assert_eq!(
            auth.authenticate(Some("Bearer fc-bob")).unwrap().as_str(),
            "bob"
        );
        for bad in [
            None,
            Some("Bearer nope"),
            Some("fc-alice"),
            Some("Bearer "),
            Some("Basic fc-alice"),
        ] {
            assert_eq!(
                auth.authenticate(bad).unwrap_err().code,
                ErrorCode::Unauthorized,
                "{bad:?}"
            );
        }
    }
}
