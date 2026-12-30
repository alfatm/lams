#!/usr/bin/env bash
# Installs LAMS as on a new host, uses it, upgrades it and brings a backup back. Everything it makes is thrown away.
#   check-install.sh <lams>
# LAMS_MODEL_DIR may name an installed model; without it the search goes by words.
set -euo pipefail
lams=$(realpath "$1")
compose=$(realpath "$(dirname "$0")/../compose.yaml")
image=$(sed -n 's/^ *image: *//p' "$compose")
home=$(mktemp -d)
export LAMS_INSTANCE=lams-check-$$ LAMS_CONFIG_DIR=$home/config LAMS_BACKUP_DIR=$home/backups
export LAMS_MODEL_DIR=${LAMS_MODEL_DIR:-$home/model}
unset LAMS_DATABASE_URL LAMS_TOKEN
port=$((20000 + RANDOM % 20000))
cleanup() {
  docker rm -fv "$LAMS_INSTANCE-pgrust-1" "$LAMS_INSTANCE-old" >/dev/null 2>&1 || true
  docker volume rm "${LAMS_INSTANCE}_data" >/dev/null 2>&1 || true
  docker network rm "${LAMS_INSTANCE}_default" >/dev/null 2>&1 || true
  rm -rf "$home"
}
trap cleanup EXIT
step() { echo "== $*"; }
# Prints one value of the answer, or fails with the whole answer.
get() { # <jq filter> <lams arguments...>
  local filter=$1 answer; shift
  answer=$("$lams" "$@") || { echo "lams $1: $answer" >&2; return 1; }
  jq -er "$filter" <<<"$answer"
}
expect() { if [ "$1" != "$2" ]; then echo "expected '$2', got '$1'" >&2; exit 1; fi; }

step "a first start that is cut short, and then goes on"
mkdir "$home/bin"
cat >"$home/bin/docker" <<END
#!/bin/sh
case " \$* " in *" up "*) exit 1;; esac
exec $(command -v docker) "\$@"
END
chmod +x "$home/bin/docker"
if PATH=$home/bin:$PATH "$lams" up --port "$port" >/dev/null; then echo "it did not fail" >&2; exit 1; fi
if "$lams" search keyring >/dev/null; then echo "it answers without a database" >&2; exit 1; fi
expect "$(get .data.initialized up)" true
git init -q "$home/api"; git -C "$home/api" remote add origin git@github.com:acme/api.git
cd "$home/api"

step "save and search over MCP"
say() { jq -cn --arg method "$1" --argjson params "$2" --argjson id "$3" '{jsonrpc: "2.0", id: $id, method: $method, params: $params}'; }
client='{"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "check", "version": "0"}}'
answers=$({
  say initialize "$client" 1
  echo '{"jsonrpc": "2.0", "method": "notifications/initialized"}'
  say tools/call '{"name": "mem_save", "arguments": {"type": "decision", "title": "Tokens live in the keyring", "content": "Files leaked through backups"}}' 2
  sleep 2
  say tools/call '{"name": "mem_search", "arguments": {"query": "keyring tokens"}}' 3
  sleep 2
} | "$lams" mcp 2>/dev/null)
jq -es 'map(select(.id == 3))[0].result.content[0].text | contains("Tokens live in the keyring")' <<<"$answers" >/dev/null

step "the same database after the container is gone"
docker rm -f "$LAMS_INSTANCE-pgrust-1" >/dev/null
expect "$(get '.data.initialized | not' up)" true
id=$(get '.data.results[0].id' search keyring)

step "a restart above the limit of memory, but not while somebody is at work"
container=$LAMS_INSTANCE-pgrust-1
restarts() { docker inspect -f '{{.RestartCount}}' "$container"; }
if LAMS_DB_MEMORY_MAX=4g "$lams" up >/dev/null; then echo "it took 4g for a number" >&2; exit 1; fi
LAMS_DB_MEMORY_MAX=1 "$lams" up >/dev/null
sleep 12
expect "$(restarts)" 0
docker exec "$container" psql -qU lams -c 'BEGIN' -c 'SELECT 1' -c 'SELECT pg_sleep(25)' >/dev/null &
sleep 1
docker exec "$container" touch -d '2 hours ago' /tmp/lams-ready
sleep 14
expect "$(restarts)" 0
wait $!
for _ in $(seq 30); do if [ "$(restarts)" = 1 ]; then break; fi; sleep 1; done
expect "$(restarts)" 1
# It has begun to start, and answers a moment later.
for _ in $(seq 30); do if docker exec "$container" pg_isready -q -h 127.0.0.1 -U lams; then break; fi; sleep 1; done
expect "$(get '.data.results[0].id' search keyring)" "$id"
"$lams" up >/dev/null

step "backup, damage, restore"
file=$(get .data.file backup)
revision=$(get '.data.current[0].revision' get "$id")
get .data.revision revise "$id" --expected-revision "$revision" --title "A mistake" >/dev/null
get .data.replaced restore "$file"
expect "$(get '.data.current[0].title' get "$id")" "Tokens live in the keyring"

step "another server image: a backup first"
docker rm -f "$LAMS_INSTANCE-pgrust-1" >/dev/null
url=$(jq -r .database_url "$LAMS_CONFIG_DIR/config.json")
password=${url#*:*:}; password=${password%%@*}
docker tag "$image" "$LAMS_INSTANCE-old:1"
sed "s|image: .*|image: $LAMS_INSTANCE-old:1|" "$compose" >"$home/old.yaml"
LAMS_DB_PASSWORD=$password LAMS_DB_PORT=$port docker compose -p "$LAMS_INSTANCE" -f "$home/old.yaml" up -d --wait 2>/dev/null
get .data.backup.file up
docker rmi "$LAMS_INSTANCE-old:1" >/dev/null
get '.data.results[0].title' search keyring

step "doctor"
get '.data.checks[] | "\(.verdict)\t\(.name)\t\(.detail)"' doctor

step "a lost configuration is not a new start"
mv "$LAMS_CONFIG_DIR/config.json" "$home/lost.json"
if "$lams" up >"$home/answer"; then echo "it started anew" >&2; exit 1; fi
jq -e '.error.message | contains("earlier installation")' "$home/answer" >/dev/null
echo "== fine"
