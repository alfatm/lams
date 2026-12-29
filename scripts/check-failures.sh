#!/usr/bin/env bash
# What becomes of confirmed memories when the power fails and when the disk is full. Everything it makes is thrown away.
#   check-failures.sh <lams> [rounds]
# The database keeps its files on a file system inside of one file. A clone of that file, taken while agents write, holds
# only what had reached the disk: what a host finds after a power cut. The clone needs btrfs or XFS under target/, the
# mount a privileged container. LAMS_PGRUST_IMAGE tries another image.
set -euo pipefail
cd "$(dirname "$0")/.."
lams=$(realpath "$1") rounds=${2:-10}
image=${LAMS_PGRUST_IMAGE:-$(sed -n 's/^ *image: *//p' compose.yaml)}
mkdir -p target; work=$(mktemp -d "$PWD/target/failures.XXXX")
name=lams-failures-$$ port=$((20000 + RANDOM % 20000)) http=$((40000 + RANDOM % 9000)) serve=
export LAMS_CONFIG_DIR=$work/config LAMS_MODEL_DIR=${LAMS_MODEL_DIR:-$work/model} LAMS_SESSION=check
export LAMS_DATABASE_URL=postgres://lams:check@127.0.0.1:$port/lams
unset LAMS_TOKEN
off() {
  if [ -n "$serve" ]; then kill "$serve" 2>/dev/null || true; wait "$serve" 2>/dev/null || true; serve=; fi
  docker rm -fv "$name" >/dev/null 2>&1 || true
}
trap 'off; rm -rf "$work"' EXIT

# A device that the kernel makes for the mount does not appear in the container by itself.
# shellcheck disable=SC2016
mount='losetup -f >/dev/null; for n in $(seq 0 15); do [ -e /dev/loop$n ] || mknod /dev/loop$n b 7 $n; done; mount -o loop /disk'
power_on() { # <disk>
  docker run -d --privileged --name "$name" -p "127.0.0.1:$port:5432" -v "$1:/disk" --entrypoint sh \
    -e POSTGRES_USER=lams -e POSTGRES_DB=lams -e POSTGRES_PASSWORD=check -e PGDATA=/var/lib/postgresql/data/files "$image" -c \
    "$mount /var/lib/postgresql/data && exec docker-entrypoint.sh postgres" >/dev/null
  for _ in $(seq 240); do
    if docker exec "$name" pg_isready -q -h 127.0.0.1 -U lams 2>/dev/null; then return; fi
    if [ "$(docker inspect -f '{{.State.Running}}' "$name")" = false ]; then break; fi
    sleep .25
  done
  docker logs --tail 20 "$name" >&2
  return 1
}
serve() {
  "$lams" serve --listen "127.0.0.1:$http" >"$work/serve.log" 2>&1 & serve=$!
  for _ in $(seq 100); do
    if curl -sf "127.0.0.1:$http/health" >/dev/null; then return; fi
    sleep .1
  done
  cat "$work/serve.log" >&2
  return 1
}
# Saves until it is stopped, and writes down the id of every confirmed memory.
write() { # <writer> <file> <repeats of the filler>
  local filler n=0 answer
  filler=$(printf 'The queue retries every payment three times before it gives up. %.0s' $(seq "$3"))
  while [ -e "$work/writing" ]; do
    n=$((n + 1))
    answer=$(jq -cn --arg title "Writer $1 note $n of $2" --arg content "$filler" --arg directory "$work" \
      '{type: "decision", scope: "global", $title, $content, $directory}' |
      curl -s -m 30 "127.0.0.1:$http/v1/mem_save" -H "Authorization: Bearer $token" \
        -H 'Content-Type: application/json' -d @-) || true
    jq -r 'select(.ok) | .data.id' <<<"$answer" >>"$work/$2.saved" 2>/dev/null || true
    jq -r 'select(.ok | not) | .error.code' <<<"$answer" >>"$work/$2.refused" 2>/dev/null || true
  done
}
# Fails unless every id of the file is here, and the audit fits.
compare() { # <file of ids>
  "$lams" audit verify >"$work/verified" || { cat "$work/verified" >&2; return 1; }
  rm -f "$work/all.jsonl"
  "$lams" export "$work/all.jsonl" >/dev/null
  jq -r '.memory.id // empty' "$work/all.jsonl" | sort -u >"$work/here"
  sort -u "$1" >"$work/expected"
  comm -23 "$work/expected" "$work/here" >"$work/lost"
  if [ -s "$work/lost" ]; then echo "lost: $(wc -l <"$work/lost") of $(wc -l <"$work/expected")" >&2; return 1; fi
}
new_disk() { truncate -s "$1" "$work/disk"; mkfs.ext4 -q "$work/disk"; }
begin() {
  power_on "$work/disk"
  # As `lams up` does it.
  docker exec "$name" sh -c 'sync "$PGDATA"/*.conf'
  "$lams" init >/dev/null
  token=$("$lams" principal add writer | jq -r .data.token)
  "$lams" principal grant writer --all --level write >/dev/null
  serve
}

echo "== power cuts"
new_disk 4G
begin
total=0
touch "$work/power.saved" "$work/writing"
writers=()
for writer in $(seq 8); do write "$writer" power 10 & writers+=($!); done
for round in $(seq "$rounds"); do
  sleep "$((RANDOM % 3)).$((RANDOM % 10))"
  cp "$work/power.saved" "$work/confirmed.$round"
  cp --reflink=always "$work/disk" "$work/cut.$round"
done
rm "$work/writing"; wait "${writers[@]}"
off
for round in $(seq "$rounds"); do
  power_on "$work/cut.$round"
  compare "$work/confirmed.$round"
  "$lams" save --scope global --type decision --title "After the cut $round" --content "It still writes" >/dev/null
  total=$(wc -l <"$work/confirmed.$round")
  echo "cut $round: all $total confirmed memories are here"
  off
  rm "$work/cut.$round"
done

echo "== a full disk"
rm "$work/disk"
new_disk 512M
begin
touch "$work/full.saved" "$work/full.refused" "$work/writing"
# Leaves 40 MiB, which the write-ahead log alone fills soon.
docker exec "$name" sh -c 'cd /var/lib/postgresql/data && free=$(df -Pm . | tail -1 | tr -s " " | cut -d" " -f4) && fallocate -l "$((free - 40))M" ballast'
writers=()
for writer in $(seq 8); do write "$writer" full 400 & writers+=($!); done
for _ in $(seq 600); do
  if [ "$(wc -l <"$work/full.refused")" -ge 20 ]; then break; fi
  sleep .5
done
rm "$work/writing"; wait "${writers[@]}"
echo "$(wc -l <"$work/full.saved") confirmed, then refused with: $(sort "$work/full.refused" | uniq -c | tr -s ' \n' ' ')"
[ -s "$work/full.refused" ] || { echo "the disk was never full" >&2; exit 1; }
docker exec "$name" df -h /var/lib/postgresql/data | tail -1 || true
docker logs --tail 3 "$name" 2>&1
off
# Room is made while the database is off, as an owner would.
docker run --rm --privileged -v "$work/disk:/disk" --entrypoint sh "$image" -c "$mount /mnt && rm /mnt/ballast && umount /mnt"
power_on "$work/disk"
compare "$work/full.saved"
"$lams" save --scope global --type decision --title "After the full disk" --content "It writes again" >/dev/null
echo "after making room all of them are here, and it writes again"
