# Caddy workstation gateway

Caddy gives the local stacks an HTTPS address. It is a development convenience: the production image
contains no proxy, and in production your load balancer or ingress terminates TLS.

| Address | Purpose |
| :--- | :--- |
| `https://sda.localtest.me:8443`, `https://localhost:8443` | HTTPS, certificate from Caddy's own local CA |
| `http://sda.localtest.me:8888`, `http://localhost:8888` | Plain HTTP |
| `https://sda.localtest.me:8443/sda/api/v1/...` | Prefix alias for `/v1/...` |

`*.localtest.me` resolves to `127.0.0.1` in public DNS, so `/etc/hosts` needs no entry (it does need
working DNS). All ports are published on `127.0.0.1` only.

## Files

| File | Used by | Upstream |
| :--- | :--- | :--- |
| `Caddyfile` | `make dev`, `make prod-run` | `api:8080` |
| `Caddyfile.dev-hot` | `make dev-hot` | `host.docker.internal:8080` |

Caddy appends one `X-Forwarded-For` address. The compose files and `scripts/docker-dev-hot.sh` set
`RATE_LIMIT_TRUSTED_PROXY_HOPS=1` so the API rate-limits the caller rather than Caddy. The API port is
also published on `127.0.0.1`. A client that connects there, past Caddy, can set `X-Forwarded-For`
itself. That is accepted because the port is loopback-only.

## Trusting the local certificate

Clients do not trust the local CA until you tell them to. Export the root certificate and pass it to
curl (the container is `astrea-caddy`, `astrea-dev-caddy` or `astrea-dev-hot-caddy`, depending on the stack):

```bash
docker cp astrea-caddy:/data/caddy/pki/authorities/local/root.crt ./caddy-root.crt
curl --cacert ./caddy-root.crt https://sda.localtest.me:8443/health
```

## Client certificates (RFC 8705)

The API never sees the TLS handshake. For certificate-bound tokens it relies on a proxy to report the
client certificate's thumbprint in `X-Client-Cert-Fingerprint`, and it reads that header only when
`MTLS_TRUSTED_CERT_HEADER=true`.

**These Caddyfiles do not request client certificates.** They delete `X-Client-Cert-Fingerprint` and
`X-Client-Cert-Hash` from every request, because a value sent by the caller proves nothing. Leave
`MTLS_TRUSTED_CERT_HEADER` unset with this gateway.

A proxy that really terminates mTLS must do three things:

1. verify the client certificate against your CA;
2. delete any `X-Client-Cert-Fingerprint` and `X-Client-Cert-Hash` the caller sent;
3. set `X-Client-Cert-Fingerprint` to the SHA-256 of the DER certificate, base64url-encoded without padding
   (`x5t#S256`; 43 characters).

Caddy's and Envoy's built-in fingerprints are hexadecimal, so they do not match. HAProxy (2.4 or later) can
produce the required form directly:

```haproxy
frontend sda
    mode http
    bind :443 ssl crt /etc/haproxy/server.pem ca-file /etc/haproxy/client-ca.pem verify required
    http-request del-header X-Client-Cert-Fingerprint
    http-request del-header X-Client-Cert-Hash
    http-request set-header X-Client-Cert-Fingerprint %[ssl_c_der,sha2(256),ub64enc]
    default_backend astrea

backend astrea
    mode http
    server api 10.0.0.10:8080 check
    option httpchk GET /ready
```

Then set `MTLS_TRUSTED_CERT_HEADER=true` on the API, and make sure the API port can be reached **only**
through that proxy: anyone who can connect to it directly can forge the header.

To compute the thumbprint of a certificate, for example for `certThumbprint` in the client registry:

```bash
openssl x509 -in client.pem -outform DER | openssl dgst -sha256 -binary | openssl base64 -A | tr '+/' '-_' | tr -d '='
```
