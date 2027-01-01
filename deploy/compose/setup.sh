#!/bin/sh
# Creates .env and secrets/ for compose.yaml. macOS and Linux; needs openssl. Keeps what already exists.
# Usage: ./setup.sh ADMIN_EMAIL [HOSTNAME]
set -eu

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
  echo "usage: $0 ADMIN_EMAIL [HOSTNAME]" >&2
  exit 2
fi
email=$1
host=${2:-localhost}
case "$email$host" in
  *[!A-Za-z0-9.@_+-]*) echo "unexpected character in the e-mail address or host name" >&2; exit 2 ;;
esac
case $email in ?*@?*) ;; *) echo "not an e-mail address: $email" >&2; exit 2 ;; esac
command -v openssl >/dev/null || { echo "openssl is required" >&2; exit 1; }
cd "$(dirname "$0")"

# The directory is closed to other users. The files in it are readable, because each container runs
# under its own user id and sees only the files mounted into it.
umask 022
mkdir -p secrets/tls feeds
chmod 700 secrets

if [ ! -s secrets/rsa_private.pem ]; then
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out secrets/rsa_private.pem
  rm -f secrets/rsa_public.pem
fi
[ -s secrets/rsa_public.pem ] ||
  openssl pkey -in secrets/rsa_private.pem -pubout -out secrets/rsa_public.pem
for name in postgres_password redis_password admin_password; do
  [ -s "secrets/$name" ] || openssl rand -hex 24 | tr -d '\n' > "secrets/$name"
done
# openssl creates private keys with mode 0600 whatever the umask is.
chmod 644 secrets/*.pem secrets/*_password

if [ -e .env ]; then
  echo ".env exists and was left as it is"
else
  sed -e "s/^ASTREA_HOSTNAME=.*/ASTREA_HOSTNAME=$host/" \
    -e "s/^BOOTSTRAP_ADMIN_EMAIL=.*/BOOTSTRAP_ADMIN_EMAIL=$email/" .env.example > .env
fi
echo "Ready. Next: docker compose up -d --build --wait"
echo "The administrator's password is in $(pwd)/secrets/admin_password"
