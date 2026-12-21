#!/usr/bin/env bash
# shellcheck disable=SC2016 # fixtures are literal PKGBUILD text
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
script=$here/pkgbuild-srcinfo.sh
t=$(mktemp -d)
trap 'rm -rf -- "$t"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
expect() { # file pattern
  grep -qxF -- "$2" "$1" || fail "expected line '$2' in $1; got:"$'\n'"$(cat "$1")"
}

# scalar + array fields, default pkgbase = pkgname
mkdir -p "$t/basic"
cat > "$t/basic/PKGBUILD" <<'EOF'
pkgname=pkg-a
pkgver=1.2.3
pkgrel=2
epoch=1
pkgdesc="A test package"
url="https://example.org/pkg-a"
arch=('x86_64')
license=('MIT')
depends=('glibc' 'zlib')
makedepends=('cmake')
source=("https://example.org/pkg-a-$pkgver.tar.gz")
sha256sums=('0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef')
EOF
out=$(bash "$script" "$t/basic/PKGBUILD")
printf '%s\n' "$out" > "$t/basic.out"
expect "$t/basic.out" 'pkgbase = pkg-a'
expect "$t/basic.out" '	pkgdesc = A test package'
expect "$t/basic.out" '	pkgver = 1.2.3'
expect "$t/basic.out" '	pkgrel = 2'
expect "$t/basic.out" '	epoch = 1'
expect "$t/basic.out" '	url = https://example.org/pkg-a'
expect "$t/basic.out" '	arch = x86_64'
expect "$t/basic.out" '	license = MIT'
expect "$t/basic.out" '	depends = glibc'
expect "$t/basic.out" '	depends = zlib'
expect "$t/basic.out" '	makedepends = cmake'
expect "$t/basic.out" '	source = https://example.org/pkg-a-1.2.3.tar.gz'
expect "$t/basic.out" '	sha256sums = 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'
expect "$t/basic.out" 'pkgname = pkg-a'

# split package: pkgbase differs from pkgname
mkdir -p "$t/split"
cat > "$t/split/PKGBUILD" <<'EOF'
pkgbase=pkg-b
pkgname=pkg-b-sub
pkgver=0.1.0
pkgrel=1
pkgdesc="Split test"
url="https://example.org/pkg-b"
arch=('any')
license=('BSD')
depends=('bash')
source=("https://example.org/pkg-b.tar.gz")
sha256sums=('SKIP')
EOF
out=$(bash "$script" "$t/split/PKGBUILD")
printf '%s\n' "$out" > "$t/split.out"
expect "$t/split.out" 'pkgbase = pkg-b'
expect "$t/split.out" 'pkgname = pkg-b-sub'
expect "$t/split.out" '	arch = any'
expect "$t/split.out" '	source = https://example.org/pkg-b.tar.gz'

# no arguments: non-zero exit
if bash "$script" >/dev/null 2>&1; then
  fail "expected non-zero exit without arguments"
fi

echo "pkgbuild-srcinfo tests passed"
