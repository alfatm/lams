#!/usr/bin/env bash
# Runs the tests against a throwaway pgrust. Arguments go to `cargo nextest run`.
# LAMS_PGRUST_IMAGE tries another image than the one in compose.yaml.
set -euo pipefail
cd "$(dirname "$0")/.."
image=${LAMS_PGRUST_IMAGE:-$(sed -n 's/^ *image: *//p' compose.yaml)}
export LAMS_INSTANCE=lams-test-$$
name=$LAMS_INSTANCE-pgrust-1
trap 'docker rm -fv "$name" >/dev/null 2>&1' EXIT
docker run -d --name "$name" -e POSTGRES_HOST_AUTH_METHOD=trust -e LAMS_MEMORY_MAX=4294967296 -p 127.0.0.1::5432 \
  "$image" postgres -c max_connections=400 >/dev/null
# The init scripts run on a server without TCP, so an answer over TCP is the real one.
for _ in $(seq 120); do
  if docker exec "$name" psql -h 127.0.0.1 -U postgres -Atc 'select version()' 2>/dev/null; then up=1; break; fi
  sleep .5
done
if [ -z "${up:-}" ]; then docker logs "$name" | tail; exit 1; fi
port=$(docker port "$name" 5432 | head -1 | cut -d: -f2)
LAMS_TEST_DATABASE_URL="postgres://postgres@127.0.0.1:$port/postgres" cargo nextest run "$@"
