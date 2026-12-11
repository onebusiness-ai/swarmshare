#!/bin/sh
# Builds every release package into dist/<version>/.
#
#   scripts/build-release.sh
#
# Needs a macOS host (Xcode command line tools, rustup with the x86_64-apple-darwin and
# aarch64-apple-darwin targets) and Docker. Linux and Windows builds run in the official
# rust:1-bullseye image: glibc 2.31 keeps the Linux app running on older distributions
# (Ubuntu 20.04+, Debian 11+).
#
# The builds update themselves from releases signed with the private half of
# scripts/update-key.pub. That key is read from SWARMSHARE_RELEASE_KEY (default:
# ~/.config/swarmshare-release/release-key); without it nothing is signed and installed
# apps won't update. Forks: make your own key (see crates/proto/examples/release.rs).
set -eu
cd "$(dirname "$0")/.."

version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
out="dist/$version"
mkdir -p "$out"
SWARMSHARE_UPDATE_KEY="$(cat scripts/update-key.pub)"
export SWARMSHARE_UPDATE_KEY
release_key="${SWARMSHARE_RELEASE_KEY:-$HOME/.config/swarmshare-release/release-key}"

echo "== macOS universal"
for t in x86_64-apple-darwin aarch64-apple-darwin; do
    cargo build --release --locked -p swarmshare --target "$t"
done
lipo -create -output target/swarmshare-universal \
    target/x86_64-apple-darwin/release/swarmshare target/aarch64-apple-darwin/release/swarmshare

echo "== Linux and Windows (Docker)"
docker run --rm -v "$PWD":/io -v swarmshare-cargo-registry:/usr/local/cargo/registry -w /io \
    -e CARGO_TARGET_DIR=/io/target/docker-bullseye -e SWARMSHARE_UPDATE_KEY \
    -e CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    -e CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    -e CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ \
    -e CXXSTDLIB=static=stdc++ \
    -e CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
    rust:1-bullseye sh -ec '
        apt-get -o Acquire::Retries=5 update -qq
        apt-get -o Acquire::Retries=5 install -y -qq g++ g++-aarch64-linux-gnu libc6-dev-arm64-cross g++-mingw-w64-x86-64 >/dev/null
        # The C++ library (for the video codec) is built in: servers and Windows lack it.
        lib() { echo "-L native=$(dirname "$($1 -print-file-name=libstdc++.a)")"; }
        export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="$(lib x86_64-linux-gnu-g++)"
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="$(lib aarch64-linux-gnu-g++)"
        export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="$(lib x86_64-w64-mingw32-g++) -C link-arg=-static -C link-arg=-lmingw32"
        rustup target add aarch64-unknown-linux-gnu x86_64-pc-windows-gnu
        for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-pc-windows-gnu; do
            cargo build --release --locked -p swarmshare --target "$t"
        done'

echo "== Linux command-line build (static musl; links on Debian 12, not 11)"
docker run --rm -v "$PWD":/io -v swarmshare-cargo-registry:/usr/local/cargo/registry -w /io \
    -e CARGO_TARGET_DIR=/io/target/docker -e SWARMSHARE_UPDATE_KEY \
    rust:1-bookworm sh -ec '
        apt-get -o Acquire::Retries=5 update -qq
        apt-get -o Acquire::Retries=5 install -y -qq musl-tools >/dev/null
        rustup target add x86_64-unknown-linux-musl
        cargo build --release --locked -p swarmshare --target x86_64-unknown-linux-musl --no-default-features'

package() { # package <binary> <target>
    stage="$(mktemp -d)"
    cp "$1" "$stage/swarmshare"
    chmod 755 "$stage/swarmshare"
    xattr -c "$stage/swarmshare" 2>/dev/null || true
    # ustar: otherwise macOS tar may store runs of zeros as a "sparse" entry, which the
    # self-updater can't read.
    COPYFILE_DISABLE=1 tar --format ustar --no-xattrs --no-mac-metadata --uid 0 --gid 0 \
        -C "$stage" -czf "$out/swarmshare-$version-$2.tar.gz" swarmshare
    # A plain entry has its name in the very first bytes.
    if [ "$(gunzip -c "$out/swarmshare-$version-$2.tar.gz" 2>/dev/null | head -c 10)" != swarmshare ]; then
        echo "$2: the package is in a format the self-updater can't read" >&2
        exit 1
    fi
    rm -rf "$stage"
}
d=target/docker-bullseye
package target/swarmshare-universal universal-apple-darwin
package "$d/x86_64-unknown-linux-gnu/release/swarmshare" x86_64-unknown-linux-gnu
package "$d/aarch64-unknown-linux-gnu/release/swarmshare" aarch64-unknown-linux-gnu
package target/docker/x86_64-unknown-linux-musl/release/swarmshare x86_64-unknown-linux-musl
cp "$d/x86_64-pc-windows-gnu/release/swarmshare.exe" "$out/swarmshare-$version-x86_64-pc-windows-gnu.exe"
chmod 644 "$out"/*
xattr -c "$out"/* 2>/dev/null || true
(cd "$out" && shasum -a 256 ./*)

if [ -f "$release_key" ]; then
    echo "== Signing"
    cargo run -q --locked -p swarmshare-proto --example release -- \
        sign "$release_key" "$SWARMSHARE_UPDATE_KEY" "$out" "$version"
    echo "Publish release.json last: it is what tells installed apps to update."
else
    echo "WARNING: no release key at $release_key; release.json was not made"
fi
