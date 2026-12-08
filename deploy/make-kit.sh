#!/bin/bash
# Build the static release binary on this machine and package the NAS deploy
# kit: dist/pingwarden-deploy-<version>.tar.gz holds the binary, the
# Dockerfile (empty runtime image), licences, the Unraid template and icon,
# and the installer. Nothing is compiled on the NAS. Prints the kit's path.
#
# Needs the musl Rust target and a musl C compiler for the bundled SQLite:
#   rustup target add x86_64-unknown-linux-musl
#   pacman -S musl          (Arch: provides musl-gcc)
#
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

TARGET=x86_64-unknown-linux-musl
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
name="pingwarden-deploy-${version}"
out="$root/dist/${name}.tar.gz"

die() { echo "error: $*" >&2; exit 1; }
[ "$(uname -m)" = x86_64 ] || die "the NAS is x86_64; build on an x86_64 host"
rustup target list --installed 2>/dev/null | grep -qx "$TARGET" \
    || die "missing Rust target; run: rustup target add $TARGET"
# cc-rs looks for x86_64-linux-musl-gcc; Arch's musl package names it musl-gcc.
if [ -z "${CC_x86_64_unknown_linux_musl:-}" ] && ! command -v x86_64-linux-musl-gcc >/dev/null; then
    command -v musl-gcc >/dev/null || die "no musl C compiler for SQLite; run: sudo pacman -S musl"
    export CC_x86_64_unknown_linux_musl=musl-gcc
fi

PINGWARDEN_VERSION="$version" cargo build --release --locked --target "$TARGET" >&2
bin="target/$TARGET/release/pingwarden"

# The image is empty, so the binary must not need a dynamic loader or libc.
if readelf -lW "$bin" | grep -q 'INTERP' || readelf -dW "$bin" | grep -q 'NEEDED'; then
    die "$bin is not statically linked"
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
k="$stage/$name"
mkdir -p "$k/target/$TARGET/release" "$k/web/vendor"
install -m 0755 "$bin" "$k/$bin"
cp -a Dockerfile .dockerignore LICENSE-MIT LICENSE-APACHE Cargo.toml unraid "$k/"
cp -a web/vendor/uPlot.LICENSE "$k/web/vendor/"
install -m 0755 deploy/install-on-unraid.sh "$k/install-on-unraid.sh"

mkdir -p dist
tar -C "$stage" --owner=0 --group=0 -czf "$out" "$name"
( cd dist && sha256sum "${name}.tar.gz" > "${name}.tar.gz.sha256" )
echo "$out"
