#!/usr/bin/env bash
# Decides whether the checked-out commit is released, and as what. Used by .github/workflows/ci.yml.
# Prints `version=X.Y.Z`, or `version=` when there is nothing to release.
#
#   (no arguments)                     from the conventional commits since the last tag:
#                                      feat = minor, fix or perf = patch, breaking = error
#   patch | minor | major              bump the last tag
#   X.Y.Z                              exactly this version
#
# A major version also needs CONFIRM_BREAKING=true.
set -euo pipefail

fail() { echo "error: $*" >&2; exit 1; }

number='(0|[1-9][0-9]*)'
last="$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*')" || fail "no version tag found"
[[ "$last" =~ ^v$number\.$number\.$number$ ]] || fail "unexpected tag $last"
major="${BASH_REMATCH[1]}" minor="${BASH_REMATCH[2]}" patch="${BASH_REMATCH[3]}"

request="${1:-}"
if [ -z "$request" ]; then
  subjects="$(git log --format=%s "$last..HEAD")"
  if grep -Eq '^[a-z]+(\([^)]*\))?!:' <<< "$subjects" ||
    grep -Eq '^BREAKING[ -]CHANGE:' <<< "$(git log --format=%b "$last..HEAD")"; then
    fail "breaking change since $last; release it by running the workflow with release_type=major"
  elif grep -Eq '^feat(\([^)]*\))?:' <<< "$subjects"; then
    request=minor
  elif grep -Eq '^(fix|perf)(\([^)]*\))?:' <<< "$subjects"; then
    request="patch"
  else
    echo "version="
    exit 0
  fi
fi

case "$request" in
  patch) version="$major.$minor.$((patch + 1))" ;;
  minor) version="$major.$((minor + 1)).0" ;;
  major) version="$((major + 1)).0.0" ;;
  *)
    version="${request#v}"
    [[ "$version" =~ ^$number\.$number\.$number$ ]] || fail "not a version: $request"
    # A tag on this commit is fine: pushing it may be what started the run.
    if tagged="$(git rev-parse -q --verify "refs/tags/v$version^{commit}")" &&
      [ "$tagged" != "$(git rev-parse HEAD)" ]; then
      fail "v$version already exists on another commit"
    fi
    ;;
esac

if [ "${version%%.*}" != "$major" ] && [ "${CONFIRM_BREAKING:-}" != true ]; then
  fail "$version changes the major version; confirm the breaking change"
fi
echo "version=$version"
