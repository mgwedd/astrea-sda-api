#!/bin/sh
# Installs or upgrades the service on this cluster from a bundle. Run as root on a server node.
# Safe to repeat: existing credentials are never replaced.
set -eu

usage() {
  cat >&2 <<'U'
usage: install-app.sh --hostname NAME [--tls-cert FILE --tls-key FILE] [--admin-email ADDRESS]
                      [--values FILE]... [--database-url-file FILE --redis-url-file FILE]

  --hostname     DNS name clients use
  --tls-cert     certificate chain for that name, PEM (needed the first time)
  --tls-key      its private key, PEM, unencrypted
  --admin-email  first admin account (first installation only)
  --values       extra chart values; the last one wins. Kept in the cluster and used again by later
                 runs without this option; giving it replaces all that were kept
  --database-url-file, --redis-url-file
                 URL of an external PostgreSQL or Redis, put into the Secret if it has none
U
  exit 2
}
die() { echo "install-app.sh: $*" >&2; exit 1; }

here=$(cd "$(dirname "$0")" && pwd)
hostname='' cert='' key='' email='' values='' database_url='' redis_url=''
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case $1 in
    --hostname) hostname=$2 ;;
    --tls-cert) cert=$2 ;;
    --tls-key) key=$2 ;;
    --admin-email) email=$2 ;;
    --database-url-file) [ -s "$2" ] || die "no such file, or empty: $2"; database_url=$2 ;;
    --redis-url-file) [ -s "$2" ] || die "no such file, or empty: $2"; redis_url=$2 ;;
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

umask 077
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# --- Credentials: created once, kept in the cluster's encrypted Secret store ---
if ! kubectl -n astrea get secret astrea-sda-api >/dev/null 2>&1; then
  [ -n "$email" ] || die "--admin-email is needed for the first installation"
  command -v openssl >/dev/null || die "needs openssl"
  mkdir "$tmp/secret"
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out "$tmp/secret/rsa-private.pem" 2>/dev/null
  openssl pkey -in "$tmp/secret/rsa-private.pem" -pubout -out "$tmp/secret/rsa-public.pem"
  for k in postgres-password redis-password bootstrap-admin-password; do
    openssl rand -hex 24 | tr -d '\n' > "$tmp/secret/$k"
  done
  printf %s "$email" > "$tmp/secret/bootstrap-admin-email"
  kubectl -n astrea create secret generic astrea-sda-api --from-file="$tmp/secret"
  created=1
fi
# add_url KEY FILE: through a file, so that the password does not appear in the process list
add_url() {
  if [ -n "$(kubectl -n astrea get secret astrea-sda-api -o "jsonpath={.data.$1}")" ]; then
    echo "$1 is in the Secret already and stays as it is"
    return
  fi
  printf '{"data":{"%s":"%s"}}' "$1" "$(tr -d '\r\n' < "$2" | base64 | tr -d '\n')" > "$tmp/patch.json"
  kubectl -n astrea patch secret astrea-sda-api --patch-file "$tmp/patch.json"
}
[ -z "$database_url" ] || add_url database-url "$database_url"
[ -z "$redis_url" ] || add_url redis-url "$redis_url"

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

# --- Values of your own: an upgrade without them would go back to one replica and empty bundled stores ---
mkdir "$tmp/values"
kept=''
if [ -n "$values" ]; then
  n=0
  for f in $values; do
    [ "$f" != -f ] || continue
    n=$((n + 1))
    cp "$f" "$tmp/values/$n.yaml"
  done
elif kubectl -n astrea get secret astrea-values >/dev/null 2>&1; then
  n=$(kubectl -n astrea get secret astrea-values -o go-template='{{len .data}}')
  for i in $(seq "$n"); do
    kubectl -n astrea get secret astrea-values -o "jsonpath={.data.$i\.yaml}" | base64 -d > "$tmp/values/$i.yaml"
    [ -s "$tmp/values/$i.yaml" ] || die "cannot read $i.yaml from the Secret astrea-values"
    values="$values -f $tmp/values/$i.yaml"
  done
  kept=1
  echo "using the $n values file(s) of the last installation"
fi

distro_values=''
[ "$DISTRO" = k3s ] || distro_values="-f $here/files/values-rke2.yaml"
# shellcheck disable=SC2086  # lists of options
helm upgrade --install astrea "$here/chart" -n astrea \
  -f "$here/chart/values-airgap.yaml" $distro_values \
  --set-string "image.tag=$IMAGE_TAG" \
  --set "ingress.hosts={$hostname}" --set "ingress.tls[0].hosts={$hostname}" \
  $values --atomic --timeout 15m

if [ -n "$values" ] && [ -z "$kept" ]; then
  kubectl -n astrea create secret generic astrea-values --from-file="$tmp/values" --dry-run=client -o yaml |
    kubectl apply -f -
fi

echo "installed: https://$hostname"
if [ -n "${created:-}" ]; then
  echo "admin password: kubectl -n astrea get secret astrea-sda-api -o jsonpath='{.data.bootstrap-admin-password}' | base64 -d"
  echo "back up that Secret to your vault: without its keys and passwords the database is of no use"
fi
