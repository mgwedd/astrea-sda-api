#!/bin/sh
# Install the pinned, hash-verified CesiumJS bundle into $1 (default .viewer-assets/cesium).
# Isolated network: set CESIUM_TARBALL to a copy of cesium-<version>.tgz; it is verified the same way.
# To upgrade, change VERSION and SHA512 together: npm view cesium@<version> dist.integrity
set -eu
VERSION="1.146.0"
SHA512="hvKkURnmc8OZ8qKNrwawl/YijwAItaWLbpAdIVNAUXODCLMjpod4PbdLuwo8Ab6ETL915MUGV2NocHFCRCeqqA=="
DEST="${1:-.viewer-assets/cesium}"

# DEST is replaced, so refuse a directory that is not an earlier install.
if [ -d "$DEST" ] && [ -n "$(ls -A "$DEST")" ] && [ ! -f "$DEST/Cesium.js" ]; then
  echo "error: $DEST is not empty and is not a Cesium install; refusing to replace it" >&2
  exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
if [ -n "${CESIUM_TARBALL:-}" ]; then
  cp "$CESIUM_TARBALL" "$TMP/cesium.tgz"
else
  (cd "$TMP" && npm pack "cesium@$VERSION" --silent >/dev/null && mv cesium-*.tgz cesium.tgz)
fi

# openssl on workstations; node in the image build stage, which has no openssl.
if command -v openssl >/dev/null 2>&1; then
  ACTUAL="$(openssl dgst -sha512 -binary "$TMP/cesium.tgz" | openssl base64 -A)"
else
  ACTUAL="$(node -e 'process.stdout.write(require("crypto").createHash("sha512").update(require("fs").readFileSync(process.argv[1])).digest("base64"))' "$TMP/cesium.tgz")"
fi
if [ "$ACTUAL" != "$SHA512" ]; then
  echo "error: cesium@$VERSION failed its SHA-512 check; nothing was installed" >&2
  echo "  expected $SHA512" >&2
  echo "  actual   $ACTUAL" >&2
  exit 1
fi

tar xzf "$TMP/cesium.tgz" -C "$TMP" package/Build/Cesium
rm -rf "$DEST"
mkdir -p "$DEST"
cp -R "$TMP/package/Build/Cesium/." "$DEST/"
echo "Cesium $VERSION (SHA-512 verified) -> $DEST"
