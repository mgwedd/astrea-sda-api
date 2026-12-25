#!/bin/sh
# Installs or upgrades the service on this cluster from a bundle. Run as root on a server node.
# Safe to repeat: existing credentials are never replaced.
set -eu

usage() {
  cat >&2 <<'U'
usage: install-app.sh --hostname NAME [--tls-cert FILE --tls-key FILE] [--admin-email ADDRESS]
                      [--values FILE]...

  --hostname     DNS name clients use
  --tls-cert     certificate chain for that name, PEM (needed the first time)
  --tls-key      its private key, PEM, unencrypted
  --admin-email  first admin account (first installation only)
  --values       extra chart values; the last one wins
U
  exit 2
}
die() { echo "install-app.sh: $*" >&2; exit 1; }

here=$(cd "$(dirname "$0")" && pwd)
hostname='' cert='' key='' email='' values=''
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case $1 in
    --hostname) hostname=$2 ;;
    --tls-cert) cert=$2 ;;
    --tls-key) key=$2 ;;
    --admin-email) email=$2 ;;
    --values)
      case $2 in *[[:space:]]*) die "no spaces in the values file's path, please" ;; esac
      [ -f "$2" ] || die "no such file: $2"
      values="$values -f $2"
      ;;
    *) usage ;;
  esac
  shift 2
done
[ -n "$hostname" ] || usage
[ "$(id -u)" = 0 ] || die "run as root"

# shellcheck source=/dev/null
. "$here/bundle.env"
export KUBECONFIG="/etc/rancher/$DISTRO/$DISTRO.yaml"
[ -r "$KUBECONFIG" ] || die "$KUBECONFIG is missing: run install-node.sh first, on this node"
if [ "$DISTRO" = k3s ]; then
  kubectl() { /usr/local/bin/k3s kubectl "$@"; }
else
  kubectl() { /var/lib/rancher/rke2/bin/kubectl "$@"; }
fi

echo "waiting for the cluster"
n=0
until kubectl wait --for=condition=Ready node --all --timeout=10s >/dev/null 2>&1; do
  n=$((n + 1))
  [ "$n" -lt 60 ] || die "the nodes are not ready: see 'journalctl -u $DISTRO*'"
  sleep 5
done

kubectl apply -f "$here/files/namespace.yaml"

# --- Credentials: created once, kept in the cluster's encrypted Secret store ---
if ! kubectl -n astrea get secret astrea-sda-api >/dev/null 2>&1; then
  [ -n "$email" ] || die "--admin-email is needed for the first installation"
  command -v openssl >/dev/null || die "needs openssl"
  umask 077
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out "$tmp/rsa-private.pem" 2>/dev/null
  openssl pkey -in "$tmp/rsa-private.pem" -pubout -out "$tmp/rsa-public.pem"
  for k in postgres-password redis-password bootstrap-admin-password; do
    openssl rand -hex 24 | tr -d '\n' > "$tmp/$k"
  done
  printf %s "$email" > "$tmp/bootstrap-admin-email"
  kubectl -n astrea create secret generic astrea-sda-api --from-file="$tmp"
  created=1
fi

if [ -n "$cert$key" ]; then
  kubectl -n astrea create secret tls astrea-tls --cert="$cert" --key="$key" --dry-run=client -o yaml |
    kubectl apply -f -
fi
kubectl -n astrea get secret astrea-tls >/dev/null 2>&1 || die "--tls-cert and --tls-key are needed the first time"

# --- RKE2 has no storage driver: PostgreSQL gets a directory on this node ---
if [ "$DISTRO" = rke2 ] && ! kubectl get pv astrea-postgres >/dev/null 2>&1; then
  node=$(uname -n | tr '[:upper:]' '[:lower:]')
  kubectl get node "$node" >/dev/null || die "no node is named $node"
  install -d -m 755 /var/lib/astrea
  install -d -m 770 -o root -g 70 /var/lib/astrea/postgres
  if command -v selinuxenabled >/dev/null && selinuxenabled; then
    chcon -t container_file_t /var/lib/astrea/postgres
  fi
  sed "s/NODE_NAME/$node/" "$here/files/rke2-storage.yaml" | kubectl apply -f -
fi

distro_values=''
[ "$DISTRO" = k3s ] || distro_values="-f $here/files/values-rke2.yaml"
# shellcheck disable=SC2086  # lists of options
helm upgrade --install astrea "$here/chart" -n astrea \
  -f "$here/chart/values-airgap.yaml" $distro_values \
  --set-string "image.tag=$IMAGE_TAG" \
  --set "ingress.hosts={$hostname}" --set "ingress.tls[0].hosts={$hostname}" \
  $values --atomic --timeout 15m

echo "installed: https://$hostname"
if [ -n "${created:-}" ]; then
  echo "admin password: kubectl -n astrea get secret astrea-sda-api -o jsonpath='{.data.bootstrap-admin-password}' | base64 -d"
  echo "back up that Secret to your vault: without its keys and passwords the database is of no use"
fi
