# Test-only TLS material

`self-signed.cert.pem` / `self-signed.key.pem` are a throwaway self-signed certificate and its
private key, generated with `openssl req -x509` for `localhost` / `127.0.0.1`. No trust store
contains it, which is the point: tests use it to prove that certificate verification fails by
default and that `skipTlsVerification` is scoped to the one request that asks for it.

The key is public by design. Never use it for anything but these tests.
