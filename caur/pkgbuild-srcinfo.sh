#!/usr/bin/env bash
# Generate the .SRCINFO subset of an AUR package from its trusted PKGBUILD.
# This is a standalone .SRCINFO generator for trusted PKGBUILD files on hosts
# without makepkg; it replaces hand-maintained duplicate metadata.
set -euo pipefail

pkgbuild=${1:?usage: pkgbuild-srcinfo.sh PKGBUILD}
cd "$(dirname "$pkgbuild")"
# The PKGBUILD comes from a signed, CI-green release commit. Sourcing defines its
# metadata and functions; package/build/check are never invoked here.
# shellcheck source=/dev/null
source "./$(basename "$pkgbuild")"

emit_scalar() {
  local field=$1 value=${!1-}
  [[ -z "$value" ]] || printf '\t%s = %s\n' "$field" "$value"
}

emit_array() {
  local field=$1 value
  declare -p "$field" >/dev/null 2>&1 || return 0
  local -n values=$field
  for value in "${values[@]}"; do
    printf '\t%s = %s\n' "$field" "$value"
  done
}

base=${pkgbase-${pkgname}}
printf 'pkgbase = %s\n' "$base"
for field in pkgdesc pkgver pkgrel epoch url install changelog; do
  emit_scalar "$field"
done
for field in \
  arch license groups depends makedepends checkdepends optdepends provides \
  conflicts replaces backup options source noextract validpgpkeys \
  md5sums sha1sums sha224sums sha256sums sha384sums sha512sums b2sums; do
  emit_array "$field"
done
printf '\npkgname = %s\n' "$pkgname"
