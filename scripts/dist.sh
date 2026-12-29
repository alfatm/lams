#!/usr/bin/env bash
# Builds the archive of a release into target/dist. The same commit gives the same bytes, wherever it is built.
#   dist.sh [target]
# Needs cargo-zigbuild and zig: they build against an old glibc, so that one binary runs on every current Linux.
set -euo pipefail
export LC_ALL=C # the order of a sorted list
cd "$(dirname "$0")/.."
target=${1:-x86_64-unknown-linux-gnu} 
glibc=2.28 # of Debian 10 and RHEL 8
version=$(cargo metadata --locked --no-deps --format-version 1 | jq -r '.packages[0].version')
export SOURCE_DATE_EPOCH; SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
# Where it was built, and which mirror the crates came from, stays out of the binary.
home=${CARGO_HOME:-$HOME/.cargo}
cargo fetch --locked --target "$target"
sysroot=$(rustc --print sysroot)
places=("$home=/cargo" "$PWD=/lams" "$sysroot=/rust")
for registry in "$home"/registry/src/*/; do places+=("${registry%/}=/crates"); done
# Where the sources of the standard library are installed, their paths are other ones than where they are not.
places+=("$sysroot/lib/rustlib/src/rust=/rustc/$(rustc -vV | sed -n 's/^commit-hash: //p')")
export RUSTFLAGS="${places[*]/#/--remap-path-prefix=}" CFLAGS="${places[*]/#/-ffile-prefix-map=}"
export CXXFLAGS=$CFLAGS
cargo zigbuild --release --locked --target "$target.$glibc" --target-dir target/dist/build
name=lams-$version-$target
rm -rf "target/dist/$name"; mkdir -p "target/dist/$name"
cp "target/dist/build/$target/release/lams" README.md LICENSE-MIT LICENSE-APACHE "target/dist/$name/"
scripts/third-party.sh "$target" >"target/dist/$name/THIRD-PARTY.md"
cd target/dist
tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner --mode='u=rwX,go=rX' -cf - "$name" |
  gzip -n >"$name.tar.gz"
sha256sum "$name.tar.gz" >"$name.tar.gz.sha256"
cat "$name.tar.gz.sha256"
