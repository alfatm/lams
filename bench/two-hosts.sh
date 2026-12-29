#!/usr/bin/env bash
# Two hosts of LAMS: how many bytes an exchange takes, and whether both hold out for a while under agents that write,
# correct, forget and search on both sides.
#   two-hosts.sh <lams> <model directory> [minutes]
set -euo pipefail
cd "$(dirname "$0")/.."
lams=$(realpath "$1") model=$(realpath "$2") minutes=${3:-0}
pgrust=${LAMS_PGRUST_IMAGE:-$(sed -n 's/^ *image: *//p' compose.yaml)}
name=lams-two-$$ client=lams-two-client:$$ work=$(mktemp -d)
trap 'docker rm -fv "$name"-{a,b} "$name"-{a,b}-db >/dev/null 2>&1 || true; docker rmi "$client" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
printf 'FROM debian:trixie-slim\nRUN apt-get update -qq && apt-get install -y -qq git >/dev/null\n' | docker build -q -t "$client" - >/dev/null
export url=postgres://lams:bench@127.0.0.1/lams
host() { # Database and LAMS share a network of their own: what leaves it is the exchange.
  docker run -d --name "$name-$1-db" -e POSTGRES_USER=lams -e POSTGRES_DB=lams -e POSTGRES_PASSWORD=bench "$pgrust" >/dev/null
  docker run -d --name "$name-$1" --network "container:$name-$1-db" -v "$lams:/usr/local/bin/lams:ro" -v "$model:/model:ro" \
    -e "LAMS_DATABASE_URL=$url" -e "LAMS_MODEL_DIR=$2" -e LAMS_CONFIG_DIR=/tmp/lams "$client" sleep infinity >/dev/null
  for _ in $(seq 120); do
    if docker exec "$name-$1-db" pg_isready -q -h 127.0.0.1 -U lams 2>/dev/null; then break; fi
    sleep .5
  done
  on "$1" init >/dev/null
}
on() { local host=$1; shift; docker exec -i "$name-$host" lams "$@"; }
address() { docker inspect -f '{{.NetworkSettings.Networks.bridge.IPAddress}}' "$name-$1-db"; }
bytes() { docker exec "$name-a" sh -c 'cat /sys/class/net/eth0/statistics/[rt]x_bytes' | jq -s add; }
exchange() { # <what>
  local before after; before=$(bytes)
  on b sync now >/dev/null
  after=$(bytes)
  echo "$1: $((after - before)) bytes"
}
save() { on "$1" save --scope global --type decision --title "$2" --content "$3" | jq -r .data.id; }

host a /nowhere; host b /nowhere
docker exec -d "$name-a" lams serve --peers "$(address a):5444"
sleep 2
code=$(on a peer pair b --all | jq -r .data.code)
on b peer add "https://$(address a):5444" --name a --all --code - <<<"$code" >/dev/null
exchange "nothing to say, the first time"
jq -c '.[]' tests/search/memories.json | while read -r note; do
  on a save --scope global --type "$(jq -r .type <<<"$note")" --title "$(jq -r .title <<<"$note")" \
    --content "$(jq -r .content <<<"$note")" </dev/null >/dev/null
done
echo "150 notes hold $(jq '[.[] | .title + .content | utf8bytelength] | add' tests/search/memories.json) bytes of text"
exchange "150 new notes"
exchange "nothing new"
save a "One more note" "Written after the others" >/dev/null
exchange "one new note"

if [ "$minutes" = 0 ]; then exit; fi
echo "== $minutes minutes"
for host in a b; do docker rm -f "$name-$host" >/dev/null; docker run -d --name "$name-$host" --network "container:$name-$host-db" \
  -v "$lams:/usr/local/bin/lams:ro" -v "$model:/model:ro" -e "LAMS_DATABASE_URL=$url" -e LAMS_MODEL_DIR=/model \
  -e LAMS_CONFIG_DIR=/tmp/lams "$client" sleep infinity >/dev/null; done
docker exec -d "$name-a" lams serve --peers "$(address a):5444"
sleep 2
code=$(on a peer pair b --all | jq -r .data.code)
on b peer add "https://$(address a):5444" --name a --all --code - <<<"$code" >/dev/null
docker exec -d "$name-b" lams serve --sync-every 5
memory() { # MiB of everything on both hosts that nobody else could use
  local id
  for id in $(docker inspect -f '{{.Id}}' "$name"-{a,b} "$name"-{a,b}-db); do
    awk '$1 == "anon" || $1 == "shmem" { sum += $2 } END { printf "%d ", sum / 1048576 }' "$(find /sys/fs/cgroup -name "docker-$id.scope" -print -quit)/memory.stat"
  done
}
end=$((SECONDS + minutes * 60))
work() { # <host>: what agents do, about twice a second
  local host=$1 turn=0 id revision
  while [ "$SECONDS" -lt "$end" ]; do
    turn=$((turn + 1))
    id=$(save "$host" "Host $host noted fact $turn" "The value is $((turn * 37)) and it was measured on host $host")
    if [ $((turn % 3)) = 0 ]; then
      revision=$(on "$host" get "$id" </dev/null | jq -r '.data.current[0].revision')
      on "$host" revise "$id" --expected-revision "$revision" --title "Host $host corrected fact $turn" </dev/null >/dev/null
    elif [ $((turn % 7)) = 0 ]; then
      revision=$(on "$host" get "$id" </dev/null | jq -r '.data.current[0].revision')
      on "$host" forget "$id" --expected-revision "$revision" </dev/null >/dev/null
    fi
    on "$host" search "measured fact $((turn / 2))" </dev/null >/dev/null
  done
  echo "$turn" >"$work/$host"
}
work a & work b &
while [ "$SECONDS" -lt "$end" ]; do echo "$(((end - SECONDS) / 60)) minutes left, MiB of lams a, lams b, database a, database b: $(memory)"; sleep $((minutes * 60 / 8)); done
wait %1 %2
sleep 30
echo "written: $(cat "$work/a") on a, $(cat "$work/b") on b; at the end: $(memory)"
for host in a b; do
  on "$host" audit verify | jq -c .data
  docker exec "$name-$host" lams export /tmp/all.jsonl >/dev/null
  docker exec "$name-$host" cat /tmp/all.jsonl | jq -cS 'select(.memory) | .memory | [.id, (.forgotten_at != null), ([.revisions[].revision] | sort)]' | sort >"$work/all.$host"
done
cmp "$work/all.a" "$work/all.b"
echo "both hold the same $(wc -l <"$work/all.a") memories"
