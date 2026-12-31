#!/usr/bin/env bash
# Builds a clean Debian that has installed LAMS as anybody would: `cargo install` of the packed crate. Prints the image.
#   host-image.sh <tag>
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
cargo package --locked --no-verify --allow-dirty --quiet --target-dir "$work/target"
mkdir "$work/crate"; tar xzf "$work"/target/package/lams-*.crate -C "$work/crate" --strip-components 1
rust=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)
cat >"$work/crate/Dockerfile" <<END
FROM rust:$rust-slim-trixie AS build
COPY . /crate
RUN cargo install --path /crate --locked --root /installed
FROM debian:trixie-slim
RUN apt-get update -qq && apt-get install -y -qq git iproute2 >/dev/null
COPY --from=build /installed/bin/lams /usr/local/bin/lams
END
docker build -q -t "$1" "$work/crate"
