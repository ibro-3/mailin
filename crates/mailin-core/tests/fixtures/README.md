# Test-only TLS fixtures

These files exist solely for `tests/imap_it_starttls.rs`:

- `starttls-ca.crt` — self-signed test CA, trusted by the test via
  `SSL_CERT_FILE` (the same mechanism the implicit-TLS suite uses).
- `starttls-server.crt` / `starttls-server.key` — server certificate for
  `localhost` / `127.0.0.1`, signed by the CA above. The key is committed
  because the certificate is meaningless without it; it is **not** used by
  the application and grants access to nothing.

The certificate is valid for 10 years from 2026-11-19. Regenerate all three
with:

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -sha256 -nodes \
  -days 3650 -subj '/CN=Mailin STARTTLS Test CA' \
  -addext 'basicConstraints=critical,CA:TRUE' \
  -keyout /tmp/ca.key -out starttls-ca.crt
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
  -subj '/CN=localhost' -keyout starttls-server.key -out /tmp/server.csr
printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n' > /tmp/server.ext
openssl x509 -req -in /tmp/server.csr -CA starttls-ca.crt -CAkey /tmp/ca.key \
  -CAcreateserial -days 3650 -sha256 -extfile /tmp/server.ext \
  -out starttls-server.crt
```

The `starttls-ca.key` used to sign is deliberately not committed.
