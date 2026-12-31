# TLS key fixtures

Two self-signed `localhost` certificates with their private keys, for the PEM
loader's tests (`src/net/tls.rs`). NOT a secret: generated for these tests only,
valid until 2126.

The keys are in the two forms the tests' certificate generator cannot write:
PKCS#1 (`RSA PRIVATE KEY`) and SEC1 (`EC PRIVATE KEY`, behind the
`EC PARAMETERS` block openssl puts in front of it).

```bash
ext='-days 36500 -subj /CN=localhost -addext subjectAltName=DNS:localhost -addext basicConstraints=critical,CA:FALSE'
openssl req -x509 -newkey rsa:2048 -nodes -keyout rsa.pem -out rsa-cert.pem $ext
openssl rsa -in rsa.pem -traditional -out rsa-key.pkcs1.pem && rm rsa.pem
openssl ecparam -name prime256v1 -genkey -out ec-key.sec1.pem
openssl req -x509 -key ec-key.sec1.pem -out ec-cert.pem $ext
```

After regenerating them, run `bash scripts/gen/fixture-manifest.sh` so that
`tests/coverage/fixture-hashes.toml` holds the new files' hashes.
