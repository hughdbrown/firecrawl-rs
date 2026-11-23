//! `WebhookClient`: delivers webhooks to user-controlled URLs. Public destinations only
//! (connection-bound validation), no redirects, 10-second limit (the documented receiver window),
//! and the documented `X-Firecrawl-Signature: sha256=<hex>` HMAC over the exact payload bytes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use fc_core::config::Config;
use fc_core::{FcError, FcResult};
use fc_policy::EgressPolicy;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use url::Url;

use crate::resolver::{DnsLookup, GuardedResolver};

/// Header carrying the payload signature.
pub const SIGNATURE_HEADER: &str = "X-Firecrawl-Signature";

/// `sha256=<hex>` HMAC-SHA256 of `payload` keyed by `secret`.
#[must_use]
pub fn sign_payload(secret: &[u8], payload: &[u8]) -> String {
    let Ok(mut mac) = <Hmac<Sha256> as KeyInit>::new_from_slice(secret) else {
        // HMAC accepts keys of any length; this branch is unreachable in practice.
        return String::from("sha256=");
    };
    mac.update(payload);
    let digest = mac.finalize().into_bytes();
    digest.iter().fold(String::from("sha256="), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Webhook delivery client.
#[derive(Debug, Clone)]
pub struct WebhookClient {
    policy: Arc<EgressPolicy>,
    client: reqwest::Client,
}

impl WebhookClient {
    /// Build with the target egress policy.
    ///
    /// # Errors
    /// Invalid allowlist or client construction failure.
    pub fn new(config: &Config, lookup: Arc<dyn DnsLookup>) -> FcResult<Self> {
        let policy = Arc::new(EgressPolicy::from_config(config)?);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(GuardedResolver::new(lookup, policy.clone())))
            .timeout(Duration::from_secs(10))
            .user_agent(config.fetch.user_agent.clone())
            .build()
            .map_err(|e| FcError::internal(format!("webhook client: {e}")))?;
        Ok(Self { policy, client })
    }

    /// POST `payload` (JSON bytes) to `url`. Returns the HTTP status.
    ///
    /// # Errors
    /// Policy violations, network failures and timeouts (the caller schedules retries).
    pub async fn deliver(
        &self,
        url: &Url,
        payload: &[u8],
        headers: &BTreeMap<String, String>,
        secret: Option<&[u8]>,
    ) -> FcResult<u16> {
        self.policy.check_url(url)?;
        fc_policy::egress::check_request_headers(headers)?;
        // Content-Type and the signature header are set by this client below; a caller
        // value would be appended next to them (http headers are multi-valued) and make
        // receivers verify the wrong signature.
        for name in headers.keys() {
            if name.eq_ignore_ascii_case(http::header::CONTENT_TYPE.as_str())
                || name.eq_ignore_ascii_case(SIGNATURE_HEADER)
            {
                return Err(FcError::bad_request(format!(
                    "webhook header `{name}` is reserved; it is set by the client"
                )));
            }
        }
        let mut req = self
            .client
            .post(url.clone())
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(payload.to_vec());
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(secret) = secret {
            req = req.header(SIGNATURE_HEADER, sign_payload(secret, payload));
        }
        let resp = req.send().await.map_err(|e| {
            let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&e);
            while let Some(inner) = source {
                if let Some(denied) = inner.downcast_ref::<crate::resolver::EgressDenied>() {
                    return FcError::from(denied.0.clone());
                }
                source = inner.source();
            }
            FcError::new(
                fc_core::ErrorCode::BadGateway,
                format!("webhook delivery failed: {e}"),
            )
        })?;
        Ok(resp.status().as_u16())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_matches_known_hmac_vector() {
        // RFC 4231 test case 2: key "Jefe", data "what do ya want for nothing?".
        assert_eq!(
            sign_payload(b"Jefe", b"what do ya want for nothing?"),
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }
}
