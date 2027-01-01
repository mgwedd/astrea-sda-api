# Bare metal and disconnected sites: RKE2 or k3s

Linux hosts with systemd, amd64 or arm64. One procedure for connected and air-gapped sites: a connected
machine collects a bundle, and nodes install from the bundle only.

| | RKE2 | k3s |
| --- | --- | --- |
| Choose it for | Government, defence, FIPS or CIS requirements | Everything else, small machines |
| Hardening here | CIS profile, FIPS-capable build, Canal | CIS guide's API server and kubelet settings |
| Per server | 4 cores, 8 GB, SSD | 2 cores, 4 GB |

"FIPS-capable" means that RKE2's Kubernetes components are built against a validated module. The host's
kernel must be in FIPS mode as well, and the service itself does not use validated cryptography
(`docs/COMPLIANCE.md`).

These scripts were checked statically. They have not been run on a host yet: rehearse on a spare one.

## 1. Bundle, on a connected machine

Needs Docker 28 or later (for `docker save --platform`), on Linux or macOS.

```sh
docker build --platform linux/amd64 -t astrea-sda-api:0.1.0 .          # from the repository root
deploy/k3s/bundle.sh --distro rke2 --image astrea-sda-api:0.1.0 --feeds ./feeds
```

The result, `deploy/k3s/bundle/rke2-amd64/`, holds the Kubernetes release, Helm, all images, the chart and
the install scripts. Downloads are compared with the SHA-256 values in [versions.env](versions.env).
Scan the images and the directory as your site requires, and carry the printed checksum of
`SHA256SUMS` on a separate path.

`--feeds` takes the offline catalogue: one CelesTrak file per group, named `<group>.json`, `.tle` or `.txt`.
The default groups are `stations`, `visual` and `last-30-days`; a missing file is an error in the log, not a stop.

## 2. Nodes

On the target, as root, after comparing the checksum:

```sh
cd rke2-amd64
sha256sum SHA256SUMS              # equal to what bundle.sh printed?
./install-node.sh first
```

For high availability add two more servers. Copy `node-token` from the first one over a safe path:

```sh
./install-node.sh server first.example.internal ./node-token
```

Settings of your own go into `/etc/rancher/<distro>/config.yaml`, for example `tls-san`. The scripts
write only to `config.yaml.d/`.

Open between nodes: 6443/tcp, 9345/tcp (RKE2), 2379-2380/tcp (servers), 10250/tcp and 8472/udp. From
clients: 443/tcp. With SELinux on, install `rke2-selinux` or `k3s-selinux` from your mirror first. A
host without any default route needs a dummy one.

## 3. Service

On the first node, with a certificate from your own CA:

```sh
./install-app.sh --hostname astrea.example.internal \
  --tls-cert fullchain.pem --tls-key key.pem --admin-email admin@example.internal
```

This creates the namespace, generates all credentials in the cluster, and installs the chart with
[values-airgap.yaml](../helm/astrea-sda-api/values-airgap.yaml): one replica, PostgreSQL and Redis in the
cluster, catalogue from `/var/lib/astrea/feeds`. Copy the Secret to your vault and sign in. Then
remove the first administrator's entries, or every start resets that account. The account itself stays:

```sh
kubectl -n astrea patch secret astrea-sda-api --type=json -p \
  '[{"op":"remove","path":"/data/bootstrap-admin-email"},{"op":"remove","path":"/data/bootstrap-admin-password"}]'
kubectl -n astrea rollout restart deployment
```

`kubectl` is at `/var/lib/rancher/rke2/bin/kubectl` (RKE2) or `k3s kubectl`; the kubeconfig is
`/etc/rancher/<distro>/<distro>.yaml`.

### Three nodes

The bundled PostgreSQL lives on one node's disk. For a service that survives the loss of a node, run
PostgreSQL and Redis outside the cluster, with their own replication, and add:

```sh
./install-app.sh --hostname astrea.example.internal \
  --tls-cert fullchain.pem --tls-key key.pem --admin-email admin@example.internal \
  --database-url-file /root/database-url --redis-url-file /root/redis-url --values /root/ha.yaml
```

Each URL file holds one line, for example `postgres://astrea:PASSWORD@db.example.internal:5432/astrea_sda?sslmode=verify-full&sslrootcert=/etc/astrea/ca/ca.pem`.
That path holds what `caCertificates` in the values gives. Delete the files afterwards: the URLs are in the Secret.

```yaml
# /root/ha.yaml
replicaCount: 3
postgres: {mode: external}
redis: {mode: external}
discovery: {mode: dedicated}
```

Clients must reach a node that runs Traefik; put a load balancer or a virtual address in front.

## Operations

- **Update the catalogue:** replace the files in `/var/lib/astrea/feeds` on every node, keep them world-readable.
  The service reads them every six hours, or when an administrator triggers a sync.
- **Upgrade:** back up, make a new bundle with a new image tag, run `install-node.sh` on each node with
  the same arguments (servers first, one at a time), then `install-app.sh`. Go up one Kubernetes minor
  version at a time. Files given with `--values` are kept in the Secret `astrea-values` and used again when
  the option is absent. To go back to the defaults, delete that Secret first.
- **Back up:** PostgreSQL as in `docs/DEPLOYMENT.md`; the cluster with `k3s etcd-snapshot save` or
  `rke2 etcd-snapshot save`, together with the server token.
- **Audit logs** of the Kubernetes API: `/var/lib/rancher/<distro>/server/logs/audit.log`, kept for 30
  days. Those of the service go to its standard output. Ship both to your log store.
- **Remove:** `/usr/local/bin/rke2-uninstall.sh` or `k3s-uninstall.sh`. `/var/lib/astrea` stays.

## Known limits

- Traffic between the service and the bundled PostgreSQL and Redis is not encrypted. It stays inside
  the cluster; with several nodes it crosses your network. Use external stores with TLS there.
- Disks are not encrypted by Kubernetes. Use LUKS or self-encrypting drives.
- A local volume's size is not enforced. Watch the free space of `/var/lib/astrea` (RKE2) or
  `/var/lib/rancher/k3s/storage`.
