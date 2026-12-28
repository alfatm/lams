#!/usr/bin/env bash
# Checks a pgrust image against the statement shapes LAMS uses.
#   run.sh <image[@digest]> [memories=50000] [crash-rounds=10]
# 1. Every shape runs under each planner setting; the answer must not depend on the plan.
# 2. One big hybrid query and HNSW: reported, not required.
# 3. kill -9 under eight writers: no acknowledged commit lost, no gap in the sequence.
# 4. pg_dump and restore: the same content.
# Needs docker and psql. The container is throwaway and listens on loopback only.
set -euo pipefail
cd "$(dirname "$0")"
image=$1 n=${2:-50000} rounds=${3:-10}
name=lams-probe-$$ work=$(mktemp -d) fail=0
trap 'docker rm -fv "$name" >/dev/null 2>&1; rm -rf "$work"' EXIT
docker run -d --name "$name" -e POSTGRES_HOST_AUTH_METHOD=trust -p 127.0.0.1::5432 "$image" >/dev/null
export PGHOST=127.0.0.1 PGUSER=postgres PGDATABASE=postgres PGPORT
wait_up() {
  PGPORT=$(docker port "$name" 5432 | head -1 | cut -d: -f2)
  for _ in $(seq 120); do
    if psql -Atc 'select 1' >/dev/null 2>&1; then return 0; fi
    sleep .5
  done
  echo "the server did not come up"; docker logs "$name" 2>&1 | tail; return 1
}
sql() { psql -X -q -At "$@"; }
verdict() { if [ "$2" = ok ]; then echo "ok    $1"; else echo "FAIL  $1: $2"; fail=1; fi; }

wait_up; sleep 3; wait_up   # the image restarts the server once after its init scripts
sql -c 'select version()'
sql -v ON_ERROR_STOP=1 -v N="$n" -f schema.sql >/dev/null

cat >"$work/vars.sql" <<'V'
\set p8 'md5(\'p8\')::uuid'
\set p3 'md5(\'p3\')::uuid'
\set m7 'md5(\'m7\')::uuid'
\set m10 'md5(\'m10\')::uuid'
\set m20 'md5(\'m20\')::uuid'
\set tq '(websearch_to_tsquery(\'english\',\'token refresh\')||websearch_to_tsquery(\'russian\',\'гонка токена\')||websearch_to_tsquery(\'simple\',\'src/db/pool.rs\'))'
SELECT vec AS qv FROM embedding WHERE memory_id=md5('m7')::uuid AND model='m1' \gset
SELECT array_agg(id ORDER BY id) AS allp FROM project \gset
SET pg_trgm.word_similarity_threshold=0.5;
V
plans=0 bad=""
for mode in force_custom_plan force_generic_plan; do
  for off in "" nestloop hashjoin mergejoin seqscan indexscan bitmapscan sort hashagg material memoize \
    "nestloop hashjoin" "hashjoin mergejoin" "seqscan bitmapscan" "indexscan bitmapscan"; do
    { cat shapes.sql "$work/vars.sql"; echo "SET plan_cache_mode=$mode;"
      for o in $off; do echo "SET enable_$o=off;"; done; cat calls.sql; } >"$work/q.sql"
    sql -f "$work/q.sql" >"$work/out" 2>&1 || true
    plans=$((plans + 1))
    if [ ! -e "$work/first" ]; then cp "$work/out" "$work/first"; fi
    if grep -q ERROR "$work/out"; then bad="refused under $mode off=[$off]: $(grep -m1 -o 'ERROR.*' "$work/out")"; fi
    if ! cmp -s "$work/first" "$work/out"; then bad="${bad:-answer differs under $mode off=[$off]}"; fi
  done
done
[ "$(wc -l <"$work/first")" -gt 200 ] || bad="too few rows: the shapes did not run"
verdict "statement shapes, $plans planner settings" "${bad:-ok}"

for extra in hybrid hnsw; do
  cat "$work/vars.sql" "$extra.sql" >"$work/q.sql"
  sql -f "$work/q.sql" >"$work/out" 2>&1 || true
  e=$(grep -o 'ERROR.*' "$work/out" || true)
  echo "info  $extra: ${e:-works}" | head -1 | cut -c1-180
done

sql -c 'truncate sync_op' -c 'update node_counter set seq=0'
for _ in $(seq 4000); do cat writer.sql; done >"$work/w.sql"
acked=0 lost=0
for r in $(seq "$rounds"); do
  for c in $(seq 8); do sql -v ON_ERROR_STOP=1 -v c=$((c * 7 + r)) -f "$work/w.sql" >"$work/ack.$c" 2>/dev/null & done
  sleep $((r % 3 + 2)); docker kill -s KILL "$name" >/dev/null; wait || true
  docker start "$name" >/dev/null; wait_up
  cat "$work"/ack.* | grep '^ack' | cut -d'|' -f2 >"$work/acks" || true
  acked=$((acked + $(wc -l <"$work/acks")))
  x=$(sql -c 'create temp table a(e uuid)' -c "\\copy a from $work/acks" -c 'select (select count(*) from a left join sync_op o on o.event_id=a.e where o.event_id is null)+abs((select seq from node_counter)-(select count(*) from sync_op))')
  lost=$((lost + x))
done
verdict "kill -9, $rounds rounds, $acked acknowledged commits" "$([ "$lost" = 0 ] && [ "$acked" -gt 0 ] && echo ok || echo "lost or gaps: $lost")"

digest="select md5(string_agg(id::text||content,'' order by id)) from revision"
docker exec "$name" sh -c 'PATH=$PATH:/usr/lib/postgresql/18/bin; createdb -U postgres restored && pg_dump -U postgres -Fc postgres >/tmp/d && pg_restore -U postgres --exit-on-error -d restored /tmp/d' 2>"$work/err" || cat "$work/err"
verdict "pg_dump and restore" "$([ "$(sql -c "$digest")" = "$(sql -d restored -c "$digest")" ] && echo ok || echo 'content differs')"
exit $fail
