#!/usr/bin/env bash
# Prints what the binary for a target is made of: every crate in it, with its licence, its source and its notices.
#   third-party.sh <target>
# shellcheck disable=SC2016 # the backticks are Markdown
set -euo pipefail
export LC_ALL=C # the order of a sorted list
cd "$(dirname "$0")/.."
packages=$(cargo tree --locked -e normal --target "$1" --prefix none --format '{p}' | awk '{print $1, substr($2, 2)}' | sort -u)
metadata=$(cargo metadata --locked --format-version 1)
echo "# What LAMS is made of"
echo
echo "LAMS itself is under MIT or Apache-2.0. The binary contains the crates below. The database, pgrust, is a program"
echo "of its own under AGPL-3.0; it is not contained and not changed: https://github.com/malisper/pgrust."
echo "Neither is the model bge-small-en-v1.5 (MIT): https://huggingface.co/BAAI/bge-small-en-v1.5."
echo "The standard library of Rust (MIT or Apache-2.0) is in the binary too."
declare -A seen
while read -r name version; do
  if [ "$name" = lams ]; then continue; fi
  IFS=$'\t' read -r licence manifest <<<"$(jq -r --arg name "$name" --arg version "$version" \
    '.packages[] | select(.name == $name and .version == $version) | [.license, .manifest_path] | @tsv' <<<"$metadata")"
  printf '\n## %s %s\n\n%s. Source: https://crates.io/crates/%s/%s\n' "$name" "$version" "$licence" "$name" "$version"
  while read -r file; do
    if [ -z "$file" ]; then continue; fi
    # Most of them are the same texts.
    sum=$(tr -d '[:space:]' <"$file" | sha256sum)
    if [ -n "${seen[$sum]:-}" ]; then printf '\n`%s`: as under %s.\n' "$(basename "$file")" "${seen[$sum]}"; continue; fi
    seen[$sum]="$name $version"
    printf '\n`%s`:\n\n```text\n' "$(basename "$file")"
    tr -d '\r' <"$file"
    printf '\n```\n'
  done <<<"$(find "$(dirname "$manifest")" -maxdepth 1 -type f \
    \( -iname 'licen[sc]e*' -o -iname 'copying*' -o -iname 'notice*' -o -iname 'copyright*' \) | sort)"
done <<<"$packages"
