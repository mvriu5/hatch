#!/bin/bash
# An unmodified database image has to become healthy and keep its data.
# Run through core-isolated.sh with docker.io/library/postgres:16-alpine.
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if ! mountpoint -q /var/lib/hatch;then echo 'Run through core-isolated.sh' >&2;exit 1;fi
d=$(mktemp -d);trap 'rm -rf "$d"' EXIT
cd "$d"
cat >compose.yaml <<'YAML'
name: pg
x-hatch: compatible
services:
  db:
    image: postgres:16-alpine
    environment: {POSTGRES_PASSWORD: local}
    healthcheck: {test: pg_isready -U postgres, interval: 5s}
  app:
    image: postgres:16-alpine
    entrypoint: [sleep, "60"]
    depends_on: {db: {condition: service_healthy}}
YAML
sql(){ "$h" core exec core-pg-db-1 psql -U postgres -tAc "$1"; }
"$h" core compose up -d
for _ in $(seq 40);do if sql 'select 1' >/dev/null 2>&1;then break;fi;sleep 0.25;done
sql 'create table t as select 42 as n' >/dev/null
"$h" core compose stop
"$h" core compose down
"$h" core compose up -d
for _ in $(seq 40);do if sql 'select 1' >/dev/null 2>&1;then break;fi;sleep 0.25;done
test "$(sql 'select n from t')" = 42
"$h" core compose down -v
test -z "$("$h" core volume ls)"
echo 'Postgres keeps its data in an automatic volume'
