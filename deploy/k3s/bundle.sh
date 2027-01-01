#!/bin/sh
# Collects everything a node needs into one directory. Run it on a connected machine (Linux or macOS)
# with Docker, then carry the directory to the site. Nothing is downloaded on the nodes.
set -eu

usage() {
  cat >&2 <<'U'
usage: bundle.sh --distro k3s|rke2 --image IMAGE:TAG [--arch amd64|arm64] [--feeds DIR]

  --distro  rke2 for FIPS/CIS-minded sites, k3s for everything else
  --image   the service image, already in the local Docker store and built for --arch
  --arch    architecture of the nodes (default amd64)
  --feeds   catalogue files to include (<group>.json, .tle or .txt)
U
  exit 2
}
die() { echo "bundle.sh: $*" >&2; exit 1; }

distro='' image='' arch=amd64 feeds=''
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case $1 in
    --distro) distro=$2 ;;
    --image) image=$2 ;;
    --arch) arch=$2 ;;
    --feeds) feeds=$2 ;;
    *) usage ;;
  esac
  shift 2
done
case $distro in k3s | rke2) ;; *) usage ;; esac
case $arch in amd64 | arm64) ;; *) usage ;; esac
[ -n "$image" ] || usage
tag=${image##*:}
case $tag in */* | "$image") die "--image needs a tag" ;; esac
[ -z "$feeds" ] || [ -d "$feeds" ] || die "no such directory: $feeds"

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=versions.env
. "$here/versions.env"
out=$here/bundle/$distro-$arch
rm -rf "$out"
mkdir -p "$out/release" "$out/images"

sha256() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
pinned() { eval "printf %s \"\$$1\""; }
# fetch URL FILE SHA256
fetch() {
  echo "downloading $(basename "$2")"
  curl -fsSL --proto '=https' --retry 3 -o "$2" "$1"
  [ "$(sha256 "$2" | cut -d' ' -f1)" = "$3" ] || { rm -f "$2"; die "checksum mismatch: $1"; }
}
# from_release FILE: the expected hash comes from the release's checksum file, itself pinned
from_release() {
  sum=$(awk -v f="$1" '$2 == f {print $1}' "$out/release/sha256sum-$arch.txt")
  [ -n "$sum" ] || die "$1 is not in the release's checksum file"
  fetch "$url/$1" "$out/release/$1" "$sum"
}

if [ "$distro" = k3s ]; then
  version=$K3S_VERSION
  repo=k3s-io/k3s sums=$(pinned "K3S_SUMS_SHA256_$arch") installer=$K3S_INSTALLER_SHA256
  bin=k3s
  [ "$arch" = amd64 ] || bin=k3s-$arch
  files="$bin k3s-airgap-images-$arch.tar.zst"
else
  version=$RKE2_VERSION
  repo=rancher/rke2 sums=$(pinned "RKE2_SUMS_SHA256_$arch") installer=$RKE2_INSTALLER_SHA256
  files="rke2.linux-$arch.tar.gz rke2-images.linux-$arch.tar.zst"
fi
urlversion=$(printf %s "$version" | sed 's/+/%2B/')
url=https://github.com/$repo/releases/download/$urlversion
fetch "$url/sha256sum-$arch.txt" "$out/release/sha256sum-$arch.txt" "$sums"
fetch "https://raw.githubusercontent.com/$repo/$urlversion/install.sh" "$out/release/install.sh" "$installer"
for f in $files; do from_release "$f"; done

fetch "https://get.helm.sh/helm-$HELM_VERSION-linux-$arch.tar.gz" "$out/helm.tar.gz" "$(pinned "HELM_SHA256_$arch")"
tar -xzf "$out/helm.tar.gz" -C "$out" --strip-components 1 "linux-$arch/helm"
rm "$out/helm.tar.gz"

got=$(docker image inspect --format '{{.Architecture}}' "$image") || die "$image is not in the local Docker store"
[ "$got" = "$arch" ] || die "$image is built for $got, the nodes are $arch"
# The chart's defaults look the images up by these names.
docker tag "$image" "astrea-sda-api:$tag"
for i in "$POSTGRES_IMAGE@$POSTGRES_DIGEST" "$REDIS_IMAGE@$REDIS_DIGEST"; do
  name=${i%@*}
  docker pull --platform "linux/$arch" "${name%:*}@${i#*@}"
  docker tag "${name%:*}@${i#*@}" "$name"
done
echo "saving images"
docker save --platform "linux/$arch" -o "$out/images/astrea.tar" "astrea-sda-api:$tag" "$POSTGRES_IMAGE" "$REDIS_IMAGE"

# The chart is copied as files, so that a site can read and review it.
cp -R "$here/../helm/astrea-sda-api" "$out/chart"
cp -R "$here/files" "$out/files"
cp "$here/install-node.sh" "$here/install-app.sh" "$out/"
mkdir "$out/feeds"
[ -z "$feeds" ] || find "$feeds" -maxdepth 1 -type f -name '*.*' -exec cp {} "$out/feeds/" \;
printf 'DISTRO=%s\nARCH=%s\nIMAGE_TAG=%s\n' "$distro" "$arch" "$tag" > "$out/bundle.env"

# shellcheck disable=SC2094  # find skips the file being written
(cd "$out" && find . -type f ! -name SHA256SUMS | LC_ALL=C sort | while IFS= read -r f; do sha256 "$f"; done > SHA256SUMS)
echo "bundle:   $out"
echo "checksum: $(sha256 "$out/SHA256SUMS" | cut -d' ' -f1)  (of SHA256SUMS; carry it separately)"
