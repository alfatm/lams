#!/usr/bin/env bash
# Two hosts with a LAMS of their own, and a line between them as over a private network: slow, losing packets, cut off now
# and then. Everything it makes is thrown away.
#   check-hosts.sh [image]
# Without an image it builds one with host-image.sh. LAMS_PGRUST_IMAGE tries another database.
set -euo pipefail
cd "$(dirname "$0")/.."
pgrust=${LAMS_PGRUST_IMAGE:-$(sed -n 's/^ *image: *//p' compose.yaml)}
name=lams-hosts-$$ image=${1:-} built='' work=$(mktemp -d)
cleanup() {
  docker rm -fv "$name"-{nas,laptop} "$name"-{nas,laptop}-db >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
  if [ -n "$built" ]; then docker rmi "$built" >/dev/null 2>&1 || true; fi
  rm -rf "$work"
}
trap cleanup EXIT
if [ -z "$image" ]; then image=lams-host:$$ built=$image; scripts/host-image.sh "$image" >/dev/null; fi
step() { echo "== $*"; }
fail() { echo "$*" >&2; exit 1; }
expect() { if [ "$1" != "$2" ]; then fail "expected '$2', got '$1'"; fi; }
declare -A repository=([nas]=/srv/work/api-server [laptop]=/root/api)
on() { # <host> <lams arguments...>
  local host=$1; shift
  docker exec -i -w "${repository[$host]}" "$name-$host" lams "$@" </dev/null
}
get() { # <host> <jq filter> <lams arguments...>: one value of the answer, or the whole answer and a failure
  local host=$1 filter=$2 answer; shift 2
  answer=$(on "$host" "$@") || { echo "$host, lams $1: $answer" >&2; return 1; }
  jq -er "$filter" <<<"$answer" || { echo "$host, lams $1 has no $filter: $answer" >&2; return 1; }
}
refusal() { local host=$1 answer; shift; answer=$(on "$host" "$@") && fail "lams $1 was not refused: $answer"; jq -r .error.code <<<"$answer"; }
line() { # <netem arguments...>: what the way out of each host does to its packets
  local host
  for host in nas laptop; do docker exec "$name-$host" tc qdisc replace dev eth0 root netem "$@"; done
}
good="delay 40ms 10ms loss 1%"
database() { # <host>
  for _ in $(seq 120); do
    if docker exec "$name-$1-db" pg_isready -q -h 127.0.0.1 -U lams 2>/dev/null; then return; fi
    sleep .5
  done
  fail "the database of $1 does not start"
}
host() { # <host> <remote>: the database and LAMS share a network of their own, and only the other host is outside of it
  docker run -d --name "$name-$1-db" --network "$name" -e POSTGRES_USER=lams -e POSTGRES_DB=lams -e POSTGRES_PASSWORD=check "$pgrust" >/dev/null
  docker run -d --init --name "$name-$1" --network "container:$name-$1-db" --cap-add NET_ADMIN -e LAMS_MODEL_DIR=/nowhere \
    -e LAMS_DATABASE_URL=postgres://lams:check@127.0.0.1/lams -e LAMS_CONFIG_DIR=/root/lams "$image" sleep infinity >/dev/null
  database "$1"
  docker exec "$name-$1" sh -c "git init -q ${repository[$1]} && git -C ${repository[$1]} remote add origin $2"
  get "$1" .ok init >/dev/null
}
serve() { # <host>
  local more=(--sync-every 2)
  if [ "$1" = nas ]; then more=(--peers "$address:5444"); fi
  docker exec -d -w "${repository[$1]}" "$name-$1" sh -c 'exec lams serve "$@" >>/tmp/serve.log 2>&1' sh "${more[@]}"
}
save() { get "$1" .data.id save --type decision --title "$2" --content "${3:-Measured on $1}" "${@:4}"; }
revisions() { on "$1" get "$2" | jq -r '.data.current[]?.revision'; }
title() { on "$1" get "$2" | jq -r '[.data.current[]?.title] | sort | join(" | ")'; }
arrives() { # <seconds> <host> <id> <title>: how long it took
  local start=$SECONDS
  while [ $((SECONDS - start)) -lt "$1" ]; do
    if [ "$(title "$2" "$3")" = "$4" ]; then echo "$2 has '$4' after $((SECONDS - start)) s"; return; fi
    sleep .5
  done
  docker exec "$name-$2" tail -5 /tmp/serve.log >&2
  fail "$2 has '$(title "$2" "$3")' and not '$4'"
}
held() { # <host>: every memory of the project with its history and its texts
  docker exec "$name-$1" rm -f /tmp/all.jsonl
  on "$1" export /tmp/all.jsonl >/dev/null
  docker exec "$name-$1" cat /tmp/all.jsonl |
    jq -cS --arg project "$project" 'select(.memory.project_id == $project) | .memory | .revisions |= sort_by(.revision)' | sort
}
same() {
  held nas >"$work/nas"; held laptop >"$work/laptop"
  diff "$work/nas" "$work/laptop" >&2 || fail "the hosts hold different memories"
  if ! [ -s "$work/nas" ]; then fail "nothing to compare"; fi
  echo "both hold the same $(wc -l <"$work/nas") memories"
}

step "two hosts, one repository under other paths and another address"
docker network create --internal -o com.docker.network.driver.mtu=1280 "$name" >/dev/null
host nas git@github.com:acme/api.git
host laptop https://github.com/acme/api
# shellcheck disable=SC2086
line $good
address() { docker inspect -f "{{(index .NetworkSettings.Networks \"$name\").IPAddress}}" "$name-nas-db"; }
address=$(address)
project=$(get nas .data.project.id project show)
expect "$(get laptop .data.project.id project show)" "$project"

step "each has written before they know each other; only the project is shared"
early=$(save nas "The queue retries three times")
own=$(save laptop "The laptop builds with sccache")
private=$(save laptop "The owner likes short answers" "Said once" --scope global)
serve nas; sleep 2
code=$(get nas .data.code peer pair laptop --project "$project")
answer=$(docker exec -i "$name-laptop" lams peer add "https://$address:5444" --name nas --project "$project" --code - <<<"$code") || fail "$answer"
expect "$(docker exec -i "$name-laptop" lams peer add "https://$address:5444" --name again --project "$project" --code - <<<"$code" | jq -r .ok)" false
serve laptop
arrives 30 laptop "$early" "The queue retries three times"
arrives 30 nas "$own" "The laptop builds with sccache"
expect "$(refusal nas get "$private")" not_found
expect "$(get laptop '.data.results[0].id' search "queue retries")" "$early"

step "the line is cut: both go on, and correct the same memory"
line loss 100%
get nas .ok revise "$early" --expected-revision "$(revisions nas "$early")" --title "The queue retries four times" >/dev/null
get laptop .ok revise "$early" --expected-revision "$(revisions laptop "$early")" --title "The queue retries five times" >/dev/null
gone=$(save nas "The staging host is called heron" "A sentence that has to disappear")
sleep 20
expect "$(title laptop "$early")" "The queue retries five times"
expect "$(refusal laptop get "$gone")" not_found
get laptop '.data.peers[0].last_error' sync status

step "the line is back: both show both corrections, and one settles them"
# shellcheck disable=SC2086
line $good
both="The queue retries five times | The queue retries four times"
arrives 120 laptop "$early" "$both"
arrives 30 nas "$early" "$both"
expect "$(get nas '.data.conflicts | length' sync status)" 1
mapfile -t current < <(revisions laptop "$early")
get laptop .ok revise "$early" --expected-revision "${current[0]}" --expected-revision "${current[1]}" --title "The queue retries six times" >/dev/null
arrives 30 nas "$early" "The queue retries six times"

step "forgotten on one host while the other one corrects it"
arrives 30 laptop "$gone" "The staging host is called heron"
line loss 100%
get laptop .ok forget "$gone" --expected-revision "$(revisions laptop "$gone")" >/dev/null
get nas .ok revise "$gone" --expected-revision "$(revisions nas "$gone")" --title "The staging host is called egret" >/dev/null
# shellcheck disable=SC2086
line $good
for _ in $(seq 240); do if [ "$(on nas get "$gone" | jq -r .error.code)" = forgotten ]; then break; fi; sleep .5; done
for host in nas laptop; do
  expect "$(refusal "$host" get "$gone")" forgotten
  if held "$host" | grep -E 'has to disappear|heron|egret' >&2; then fail "$host still holds the text"; fi
done
same

step "much to tell over a thin line that breaks in the middle, and the power of one host fails"
line loss 100%
many=$(jq length tests/search/memories.json)
jq -r '.[] | @base64' tests/search/memories.json | while read -r note; do
  note=$(base64 -d <<<"$note")
  save laptop "$(jq -r .title <<<"$note")" "$(jq -r .content <<<"$note")" >/dev/null
done
has() { docker exec "$name-nas-db" psql -h 127.0.0.1 -U lams -d lams -Atc 'SELECT count(*) FROM memory'; }
before=$(has)
line rate 60kbit delay 40ms
for _ in $(seq 1200); do if [ "$(has)" != "$before" ]; then break; fi; sleep .1; done
line loss 100%
echo "$(($(has) - before)) of $many had arrived when the line broke"
docker kill "$name-nas" "$name-nas-db" >/dev/null
docker start "$name-nas-db" >/dev/null; database nas
docker start "$name-nas" >/dev/null
expect "$(address)" "$address"
serve nas
# shellcheck disable=SC2086
line $good
last=$(save laptop "The last word")
arrives 330 nas "$last" "The last word"
get laptop .ok sync now >/dev/null
expect "$(($(has) - before))" $((many + 1))
same

step "shut out: nothing comes any more"
get nas .ok principal revoke laptop >/dev/null
late=$(save laptop "Written after the revocation")
sleep 8
expect "$(refusal nas get "$late")" not_found
get laptop '.data.peers[0].last_error' sync status
for host in nas laptop; do get "$host" '.data | "\(.entries) entries of the audit fit together"' audit verify; done
echo "== fine"
