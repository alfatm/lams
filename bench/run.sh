#!/usr/bin/env bash
# Compares LAMS with Leteo and MemHouse: the same notes, the same queries, the same door (MCP over a pipe), and for each
# the settings its authors have chosen. Everything runs in throwaway containers.
#   run.sh <directory with the programs lams, leteo, memhouse> <model directory of LAMS> <model directory of Leteo> <results>
# Build the programs from their sources first. A bare `lams`, `leteo` or `memhouse` in ONLY measures just these.
set -euo pipefail
cd "$(dirname "$0")/.."
programs=$(realpath "$1") lams_model=$(realpath "$2") leteo_model=$(realpath "$3")
mkdir -p "$4"; results=$(realpath "$4")
pgrust=${LAMS_PGRUST_IMAGE:-$(sed -n 's/^ *image: *//p' compose.yaml)}
name=lams-bench-$$ client=lams-bench-client:$$
cleanup() { docker rm -fv "$name" "$name-db" >/dev/null 2>&1 || true; }
trap 'cleanup; docker rmi "$client" >/dev/null 2>&1 || true' EXIT
printf 'FROM debian:trixie-slim\nRUN apt-get update -qq && apt-get install -y -qq git ca-certificates >/dev/null && useradd -m bench\n' |
  docker build -q -t "$client" - >/dev/null

client() { # <more docker arguments>
  docker run -d --name "$name" --user bench -v "$programs:/programs:ro" "$@" "$client" sleep infinity >/dev/null
  docker exec "$name" sh -c 'git init -q ~/field && git -C ~/field remote add origin git@github.com:acme/field.git'
}
inside() { docker exec -i -w /home/bench/field "$name" "$@"; }
database() { # <image> <user> <docker arguments>: prints the address
  local image=$1 user=$2; shift 2
  docker run -d --name "$name-db" -e "POSTGRES_USER=$user" -e "POSTGRES_DB=$user" -e POSTGRES_PASSWORD=bench "$image" "$@" >/dev/null
  local address
  address=$(docker inspect -f '{{.NetworkSettings.Networks.bridge.IPAddress}}' "$name-db")
  for _ in $(seq 120); do
    if docker exec "$name-db" pg_isready -q -h 127.0.0.1 -U "$user" 2>/dev/null; then break; fi
    sleep .5
  done
  echo "postgres://$user:bench@$address:5432/$user"
}
measure() { # <system> <other containers> <docker exec arguments> -- <command>
  local system=$1 others=$2; shift 2
  local options=()
  while [ "$1" != -- ]; do options+=("$1"); shift; done
  shift
  python3 bench/compare.py "$system" tests/search "$name" "$others" -- \
    docker exec -i -w /home/bench/field "${options[@]}" "$name" "$@" | tee "$results/$system.json"
}

lams() {
  local url; url=$(database "$pgrust" lams)
  client -v "$lams_model:/model:ro" -e LAMS_MODEL_DIR=/model -e "LAMS_DATABASE_URL=$url"
  inside /programs/lams init >/dev/null
  measure lams "$name-db" -- /programs/lams mcp
}
leteo() {
  client --network none -v "$leteo_model:/model:ro"
  inside /programs/leteo model install --from /model >/dev/null
  measure leteo - -- /programs/leteo mcp --tools=agent --project field
}
memhouse() {
  local url key; url=$(database pgvector/pgvector:pg18 memhouse)
  client
  # Fetches its model.
  inside /programs/memhouse init --database-url "$url" --template coding >/dev/null
  inside /programs/memhouse principal add agent:bench --commit >/dev/null
  key=$(inside /programs/memhouse key create agent:bench 2>/dev/null | tail -1)
  measure memhouse "$name-db" -e "MEMHOUSE_MCP_KEY=$key" -- /programs/memhouse mcp
}
for system in ${ONLY:-lams leteo memhouse}; do
  cleanup
  "$system"
done
