//! `skipTlsVerification` is scoped to the request that asks for it (PROMPT.md §1.6, M5).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::sync::Arc;

use fc_core::ErrorCode;
use fc_net::{FetchRequest, SystemLookup, TargetFetcher};
use fc_testkit::test_config;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_util::sync::CancellationToken;

/// An HTTPS server presenting the untrusted self-signed fixture certificate.
async fn self_signed_server() -> u16 {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/tls");
    let cert = CertificateDer::from_pem_file(format!("{dir}/self-signed.cert.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(format!("{dir}/self-signed.key.pem")).unwrap();
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return; // the verifying client hangs up during the handshake
                };
                let mut buf = [0u8; 2048];
                let _ = tls.read(&mut buf).await;
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                    )
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    port
}

#[tokio::test]
async fn skip_tls_verification_applies_only_to_the_request_that_sets_it() {
    let port = self_signed_server().await;
    let fetcher = TargetFetcher::new(&test_config(&[port]), Arc::new(SystemLookup)).unwrap();
    let cancel = CancellationToken::new();
    let url: url::Url = format!("https://127.0.0.1:{port}/").parse().unwrap();

    // Default: the untrusted certificate fails verification.
    let strict = FetchRequest::get(url.clone());
    let err = fetcher.fetch(&strict, &cancel).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::BadGateway, "{err}");

    // The request that opts out gets through...
    let mut insecure = FetchRequest::get(url.clone());
    insecure.skip_tls_verification = true;
    let response = fetcher.fetch(&insecure, &cancel).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), b"secret");

    // ...and the shared (verifying) client is unchanged: the next default request still fails.
    let err = fetcher.fetch(&strict, &cancel).await.unwrap_err();
    assert_eq!(
        err.code,
        ErrorCode::BadGateway,
        "verification must stay on for other requests: {err}"
    );
}
