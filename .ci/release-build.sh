#!/usr/bin/env bash
# The files of a cidr release, made by the release run (`cidr release build`; the tests ran on the commit):
#   cidr   one static x86_64 Linux binary (musl, linked by the toolchain's own rust-lld), named
#          cidr-v<version>-x86_64-unknown-linux-musl. It runs git from PATH.
#   caur   caur-v<version>.tar.gz: caur-build.sh and pkgbuild-srcinfo.sh from caur/, packed deterministically.
# The version and the output directory come from the release run; promotion adds SHA256SUMS.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
target=x86_64-unknown-linux-musl
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
export CARGO_TARGET_DIR="$work/target"
# No compiler cache or wrapper of the job's environment may touch the release's bytes: the same commit must give the same file on any
# machine (a rebuild by a reviewer compares the checksum).
export RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_BUILD_RUSTC_WRAPPER='' CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=''
# The runner slot's cache profile sets CARGO_INCREMENTAL=1, which lays the code out differently: the release is never incremental.
export CARGO_INCREMENTAL=0

# The locked sources are fetched first, so that every directory the build reads from exists when the path prefixes are listed below
# (a cargo home that has never built this tree holds none of them yet, and its paths would stay in the binary).
(cd "$work" && cargo fetch --locked --target "$target")

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Build paths end up in panic messages: map every local prefix to a neutral one, so the binary names no machine.
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]}"

# cidr links aws-lc (C code, through rustls in cidf), so the musl target needs a C compiler for musl besides the toolchain's own linker.
# The compiler is part of the checksum, so it is fixed: the job's environment may name one (CC_x86_64_unknown_linux_musl, the only
# override); otherwise it is the one of nixpkgs at the revision infra's flake.lock holds for its `nixpkgs` input (verified by its narHash),
# never a musl-gcc that happens to be on PATH and never a moving name.
if [ -z "${CC_x86_64_unknown_linux_musl:-}" ]; then
  cc_out=$(nix build --no-link --print-out-paths 'github:NixOS/nixpkgs/a32edd7654519351e48e80372a928df336394670?narHash=sha256-RjR8AyvGlWuw16XRj7C1YDEw4E27ciuyPeB2nDMzgTU%3D#pkgsCross.musl64.stdenv.cc^out') \
    || { echo "no C compiler for x86_64-unknown-linux-musl: set CC_x86_64_unknown_linux_musl" >&2; exit 1; }
  CC_x86_64_unknown_linux_musl="$cc_out/bin/x86_64-unknown-linux-musl-gcc"
fi
export CC_x86_64_unknown_linux_musl

grep -q "^version = \"$CIDR_RELEASE_VERSION\"$" "$work/Cargo.toml" || { echo "Cargo.toml does not say version $CIDR_RELEASE_VERSION" >&2; exit 1; }
# The toolchain is part of what the checksum means: say which one made this file.
rustc -vV >&2
"$CC_x86_64_unknown_linux_musl" --version | head -n 1 >&2
cd "$work"
cargo build --locked --release --target "$target"
out="$CIDR_RELEASE_DIR/cidr-v${CIDR_RELEASE_VERSION}-$target"
install -m 0755 "$CARGO_TARGET_DIR/$target/release/cidr" "$out"
# A release binary must be static and carry no build path.
file -b "$out" | grep -q 'static' || { echo "$out is not statically linked: $(file -b "$out")" >&2; exit 1; }
if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in $out" >&2; exit 1; fi
env -i "$out" --help >/dev/null || { echo "$out does not start" >&2; exit 1; }

# caur ships beside the binary in the same single-program release (the tag stays v<version>).
caur_stage="$work/caur-stage"
install -d -m 0755 "$caur_stage"
install -m 0755 "$work/caur/caur-build.sh" "$caur_stage/caur-build.sh"
install -m 0755 "$work/caur/pkgbuild-srcinfo.sh" "$caur_stage/pkgbuild-srcinfo.sh"
bash -n "$caur_stage/caur-build.sh" "$caur_stage/pkgbuild-srcinfo.sh"
caur_out="$CIDR_RELEASE_DIR/caur-v${CIDR_RELEASE_VERSION}.tar.gz"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - -C "$caur_stage" caur-build.sh pkgbuild-srcinfo.sh | gzip -n > "$caur_out"
[ "$(tar -tzf "$caur_out" | tr '\n' ' ')" = "caur-build.sh pkgbuild-srcinfo.sh " ] || { echo "unexpected entries in $caur_out" >&2; exit 1; }
