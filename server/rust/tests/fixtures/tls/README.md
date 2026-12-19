# TLS test fixtures

Self-signed certificate used by `tests/http_server.rs` to exercise `--tls-cert` / `--tls-key`.
`CN=localhost`, `subjectAltName = DNS:localhost, IP:127.0.0.1`, `CA:FALSE` (rustls rejects a
CA-marked cert used as an end-entity), RSA 2048, valid until 2126.

Regenerate from this directory:

```sh
openssl req -x509 -newkey rsa:2048 -nodes -keyout server.key -out server.crt -days 36500 -config san.cnf
```
