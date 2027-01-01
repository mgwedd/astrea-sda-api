# Linux host without containers

A hardened systemd unit for the bare binary. You provide PostgreSQL 16, a TLS proxy on the same host, and
optionally Redis. Needs systemd 250 or later: RHEL 9, Debian 12, Ubuntu 24.04. The unit has not been run yet.

## Binary

Copy the binary out of the image on a machine with Docker, for the host's architecture. Check `file` and `ldd` before you install it: this build is Alpine, and it is not promised to be a static glibc binary.

```sh
docker build --platform linux/amd64 -t astrea-sda-api:0.1.0 .      # from the repository root
id=$(docker create --platform linux/amd64 astrea-sda-api:0.1.0)
docker cp "$id:/app/astrea-sda-api" . && docker rm "$id"
file astrea-sda-api
ldd astrea-sda-api || true                                          # exit 1 here means a static binary
```

## Install, as root

```sh
install -m 755 astrea-sda-api /usr/local/bin/
install -d -m 700 /etc/astrea
install -m 600 astrea.env.example /etc/astrea/astrea.env            # edit: POSTGRES_URI, first administrator
(umask 077
 openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out /etc/astrea/rsa-private.pem
 openssl pkey -in /etc/astrea/rsa-private.pem -pubout -out /etc/astrea/rsa-public.pem)
install -m 644 astrea-sda-api.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now astrea-sda-api
curl -fsS http://127.0.0.1:8080/ready
```

Create the database first: `CREATE ROLE astrea LOGIN PASSWORD '...'; CREATE DATABASE astrea_sda OWNER astrea;`.
The service creates its tables.

## Proxy

It must terminate TLS 1.2 or later and remove `X-Client-Cert-Fingerprint` and `X-Client-Cert-Hash` from
requests. To give each client its own rate limit, set `RATE_LIMIT_TRUSTED_PROXY_HOPS` to the number
of proxies that append to `X-Forwarded-For` (1 when the proxy replaces the header with the client
address). `RATE_LIMIT_TRUST_FORWARDED_FOR` stops startup. [compose/Caddyfile](../compose/Caddyfile)
is a starting point: replace `api:8080` with `127.0.0.1:8080`.

## Operate

- Logs, including audit events: `journalctl -u astrea-sda-api`. Set the journal's retention, or forward it.
- `systemd-analyze security astrea-sda-api` lists what the unit is allowed to do.
- Extra files, such as `M2M_CLIENTS_FILE`: add a `LoadCredential=` line and `Environment=NAME=%d/file` with
  `systemctl edit astrea-sda-api`, as for the signing keys.
- Upgrade: back up the database, replace the binary, `systemctl restart astrea-sda-api`.
