# One host with Docker Compose

macOS, Windows and Linux. A TLS proxy, the API in production mode, PostgreSQL and Redis. Only the
proxy's port is published, on `127.0.0.1` until you change `BIND_ADDRESS`. For development use the
compose files in the repository root instead.

The files were checked statically; the stack has not been started yet.

## Start

You need Docker Desktop, or Docker Engine with the Compose plugin. From this directory:

| macOS, Linux | Windows (PowerShell) |
| --- | --- |
| `./setup.sh admin@example.com` | `./setup.ps1 -AdminEmail admin@example.com` |

Add a host name as second argument (`-HostName`) if other machines will connect. If Windows refuses to run the
script: `powershell -ExecutionPolicy Bypass -File setup.ps1 -AdminEmail admin@example.com`.

```sh
docker compose up -d --build --wait
```

The first build compiles the service and runs its tests. To use a finished image, set `ASTREA_IMAGE` in
`.env` and leave out `--build`; on a machine without internet access, `docker load` all four images first.

Open `https://localhost/health`. The administrator's password is in `secrets/admin_password`. Once
signing in works, empty `BOOTSTRAP_ADMIN_EMAIL` in `.env` and run `docker compose up -d`; the account stays.

## Certificate

By default, Caddy creates its own CA. Copy the root certificate and add it to the clients' trust stores:

```sh
docker compose cp proxy:/data/caddy/pki/authorities/local/root.crt astrea-root.crt
```

To use your own certificate, put `tls.crt` (full chain) and `tls.key` into `secrets/tls/`, readable for all users (the
parent directory is closed), and set `PROXY_TLS=/certs/tls.crt /certs/tls.key`.

## Settings and secrets

`.env` holds every setting, `secrets/` every credential, `feeds/` the offline catalogue files. Git ignores all
three. Run `docker compose up -d` after changing `.env`; after changing a file in `secrets/` or the
certificate, add `--force-recreate`.

- **Offline catalogue:** put `stations.json`, `visual.json` and `last-30-days.json` (or `.tle`, `.txt`) into
  `feeds/` and set `DISCOVERY_FEED_DIR=/feeds`.
- **Machine clients:** put `m2m-clients.json` into `secrets/`, and in a `compose.override.yaml` mount it into `api`
  and set `M2M_CLIENTS_FILE` to the mounted path.
- **Database password:** PostgreSQL reads it only when its volume is created. To change it later, run
  `docker compose exec postgres psql -U astrea -d astrea_sda -c '\password'`, then edit the file.

## Platform notes

- **Docker Desktop** (macOS, Windows) hides client addresses, so all clients share one rate limit and the
  logs show one address. Serve other machines from Linux. Containers start only after Docker Desktop does.
- **Linux:** published ports bypass `ufw` and `firewalld` rules. Limit access with `BIND_ADDRESS` or the
  `DOCKER-USER` chain.
- **Podman** (`podman compose`) is untested. Rootless, it needs `HTTPS_PORT=8443` or another port above 1023.
  With SELinux: `chcon -R -t container_file_t secrets feeds Caddyfile`.
- **Disk encryption** is the host's: FileVault, BitLocker or LUKS.

## Upgrade, back up, remove

[docs/DEPLOYMENT.md](../../docs/DEPLOYMENT.md) covers upgrades, backup and restore.
`docker compose down` keeps the data; `docker compose down -v` deletes the database.
