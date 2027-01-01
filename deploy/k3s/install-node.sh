#!/bin/sh
# Installs or upgrades Kubernetes on this Linux host from a bundle. Run as root. Safe to repeat.
set -eu

usage() {
  cat >&2 <<'U'
usage: install-node.sh first                      first server of a cluster
       install-node.sh server ADDRESS TOKEN_FILE  another server (three in total for high availability)
       install-node.sh agent  ADDRESS TOKEN_FILE  a node that only runs workloads

  ADDRESS     name or address of the first server
  TOKEN_FILE  copy of the file the first server prints at the end
U
  exit 2
}
die() { echo "install-node.sh: $*" >&2; exit 1; }

role=${1:-}
case $role in
  first) [ $# -eq 1 ] || usage ;;
  server | agent) [ $# -eq 3 ] || usage ;;
  *) usage ;;
esac
[ "$(id -u)" = 0 ] || die "run as root"
[ "$(uname -s)" = Linux ] || die "Linux only"
command -v systemctl >/dev/null || die "needs systemd"

here=$(cd "$(dirname "$0")" && pwd)
cd "$here"
sha256sum --quiet -c SHA256SUMS || die "the bundle is damaged or was changed"
# shellcheck source=/dev/null
. ./bundle.env
case $(uname -m) in x86_64) arch=amd64 ;; aarch64) arch=arm64 ;; *) arch=$(uname -m) ;; esac
# shellcheck disable=SC2153  # from bundle.env
[ "$arch" = "$ARCH" ] || die "the bundle is for $ARCH, this host is $arch"
ip route show default | grep -q . || die "Kubernetes needs a default route, even one that leads nowhere"

etc=/etc/rancher/$DISTRO
lib=/var/lib/rancher/$DISTRO
umask 022
mkdir -p "$etc/config.yaml.d" "$lib/agent/images"
type=server
[ "$role" != agent ] || type=agent

# --- Configuration. Yours goes into $etc/config.yaml or a later file in config.yaml.d. ---
if [ "$type" = server ]; then
  install -m 600 "files/$DISTRO-server.yaml" "$etc/config.yaml.d/10-astrea.yaml"
  # Kept if it exists, so that a site can adjust it.
  [ -e "$etc/audit-policy.yaml" ] || install -m 600 files/audit-policy.yaml "$etc/audit-policy.yaml"
else
  install -m 600 "files/$DISTRO-agent.yaml" "$etc/config.yaml.d/10-astrea.yaml"
fi
if [ "$role" = first ]; then
  [ "$DISTRO" = rke2 ] || echo 'cluster-init: true' > "$etc/config.yaml.d/20-join.yaml"
else
  install -m 600 "$3" "$etc/join-token"
  port=6443
  [ "$DISTRO" = k3s ] || port=9345
  printf 'server: https://%s:%s\ntoken-file: %s\n' "$2" "$port" "$etc/join-token" > "$etc/config.yaml.d/20-join.yaml"
fi

# --- Images: loaded from here at every start of the service, and exempt from clean-up. ---
cp images/astrea.tar "$lib/agent/images/astrea.tar"

# --- Catalogue files, readable for the service's user ---
mkdir -p /var/lib/astrea/feeds
chmod 755 /var/lib/astrea /var/lib/astrea/feeds
for f in feeds/*; do
  [ ! -f "$f" ] || install -m 644 "$f" /var/lib/astrea/feeds/
done
if command -v selinuxenabled >/dev/null && selinuxenabled; then
  rpm -q "$DISTRO-selinux" >/dev/null 2>&1 ||
    die "SELinux is on: install the $DISTRO-selinux package from your repository mirror first"
  echo 'selinux: true' > "$etc/config.yaml.d/30-selinux.yaml"
  chcon -R -t container_file_t /var/lib/astrea/feeds
fi

# --- Kubernetes ---
if [ "$DISTRO" = k3s ]; then
  install -m 644 files/k3s-sysctl.conf /etc/sysctl.d/90-k3s.conf
  sysctl -q -p /etc/sysctl.d/90-k3s.conf
  install -d -m 700 "$lib/server/logs"
  bin=k3s
  [ "$arch" = amd64 ] || bin=k3s-$arch
  install -m 755 "release/$bin" /usr/local/bin/k3s
  cp "release/k3s-airgap-images-$arch.tar.zst" "$lib/agent/images/"
  # Real client addresses for rate limits and audit events; see files/k3s-traefik.yaml.
  if [ "$type" = server ]; then
    mkdir -p "$lib/server/manifests"
    cp files/k3s-traefik.yaml "$lib/server/manifests/astrea-traefik.yaml"
  fi
  INSTALL_K3S_SKIP_DOWNLOAD=true INSTALL_K3S_SKIP_START=true INSTALL_K3S_SKIP_SELINUX_RPM=true \
    INSTALL_K3S_EXEC="$type" sh release/install.sh
  unit=k3s
  [ "$type" = server ] || unit=k3s-agent
else
  # The CIS profile refuses to start without this user and these kernel settings.
  if [ "$type" = server ] && ! id etcd >/dev/null 2>&1; then
    useradd -r -c 'etcd user' -s /sbin/nologin -M -U etcd
  fi
  INSTALL_RKE2_ARTIFACT_PATH=$here/release INSTALL_RKE2_METHOD=tar INSTALL_RKE2_TYPE="$type" sh release/install.sh
  for p in /usr/local /opt/rke2; do
    [ ! -f "$p/share/rke2/rke2-cis-sysctl.conf" ] || conf=$p/share/rke2/rke2-cis-sysctl.conf
  done
  [ -n "${conf:-}" ] || die "rke2-cis-sysctl.conf not found"
  # Only before the first start: reapplying it under running pods can disturb their networking.
  if [ ! -e /etc/sysctl.d/60-rke2-cis.conf ]; then
    install -m 644 "$conf" /etc/sysctl.d/60-rke2-cis.conf
    sysctl -q -p /etc/sysctl.d/60-rke2-cis.conf
  fi
  unit=rke2-$type
  if [ "$(cat /proc/sys/crypto/fips_enabled 2>/dev/null || echo 0)" != 1 ]; then
    echo "note: this host's kernel is not in FIPS mode" >&2
  fi
fi

install -m 755 helm /usr/local/bin/helm
systemctl enable "$unit"
echo "starting $unit; the first start takes a few minutes"
systemctl restart "$unit"

if [ "$role" = first ]; then
  echo "token for further nodes: $lib/server/node-token"
  echo "next: ./install-app.sh"
fi
