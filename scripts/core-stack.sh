#!/bin/bash
# Stopping, init, several files and networks, and file sync in Core Compose.
# Run through core-isolated.sh with busybox:1.37.
set -euo pipefail
trap 'echo "Failed in line $LINENO" >&2' ERR
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if ! mountpoint -q /var/lib/hatch;then echo 'Run through core-isolated.sh' >&2;exit 1;fi
c(){ "$h" core "$@"; }
ok(){ echo "ok: $*"; }
now(){ date +%s%3N; }
d=$(mktemp -d);cd "$d"
watcher=
trap 'if [[ $? != 0 && -f watch.log ]];then cat watch.log;fi;if [[ -n $watcher ]];then kill "$watcher" 2>/dev/null || true;fi' EXIT

# PID 1 forwards signals, reaps orphans and passes the exit code on.
id=$(c create --init busybox:1.37 sh -c 'trap "exit 7" TERM; (sleep 0.2 &) ; while :;do sleep 0.1;done')
c start "$id";sleep 0.6
test "$(c exec "$id" sh -c 'cat /proc/[0-9]*/stat' | grep -c ' Z ' || true)" = 0
c exec "$id" cat /proc/1/cmdline | tr '\0' ' ' | grep -q '^/dev/hatch-init sh'
c stop "$id";test "$(c wait "$id")" = 7;c rm "$id"
id=$(c create --init busybox:1.37 sleep 60);c start "$id";begin=$(now);c stop "$id"
test $(($(now)-begin)) -lt 2000
test "$(c wait "$id")" = 143;c rm "$id"
id=$(c create --init busybox:1.37 /missing);c start "$id" || true;test "$(c wait "$id")" = 127;c rm "$id"
# Without stdin_open a shell reads the end of its input and exits.
id=$(c create busybox:1.37 sh);c start "$id";sleep 0.3
test "$(c inspect --format '{{.State.Status}}' "$id")" = exited;c rm "$id"
id=$(c create -i busybox:1.37 sh);c start "$id";sleep 0.3
test "$(c inspect --format '{{.State.Status}}' "$id")" = running;c rm -f "$id"
ok 'init and stdin'

cat >compose.yaml <<'YAML'
name: stop
services:
  db:
    image: busybox:1.37
    command: [sh, -c, 'trap "sleep 0.5; cp /proc/uptime /log/db; exit 0" TERM; while :;do sleep 0.05;done']
    volumes: [log:/log]
  app:
    image: busybox:1.37
    command: [sh, -c, 'trap "sleep 0.5; cp /proc/uptime /log/app; exit 0" TERM; while :;do sleep 0.05;done']
    volumes: [log:/log]
    depends_on: [db]
  a: {image: "busybox:1.37", command: [sleep, "60"], stop_grace_period: 1s}
  b: {image: "busybox:1.37", command: [sleep, "60"], stop_grace_period: 1s}
  c: {image: "busybox:1.37", command: [sleep, "60"], stop_grace_period: 1s}
volumes: {log: }
YAML
c compose up -d
begin=$(now);c compose down;took=$(($(now)-begin))
# Three unresponsive services take one second together, not three.
echo "down took $took ms"
test $took -ge 1000;test $took -lt 2500
log=/var/lib/hatch/core/volumes/core-stop-log/data
test "$(cut -d" " -f1 $log/app | tr -d .)" -lt "$(cut -d" " -f1 $log/db | tr -d .)"
c compose up -d a;begin=$(now);c compose stop -t 0;test $(($(now)-begin)) -lt 700
c compose down -v
ok "ordered parallel stop in $took ms"

cat >compose.yaml <<'YAML'
name: nets
services:
  web:
    image: busybox:1.37
    command: [sleep, "60"]
    init: true
    networks: [front, back]
  proxy: {image: "busybox:1.37", command: [httpd, -f, -p, "80", -h, /etc], init: true, networks: [front]}
  db:
    image: busybox:1.37
    command: [sh, -c, 'mkdir /tmp/w; echo data >/tmp/w/index.html; exec httpd -f -p 80 -h /tmp/w']
    tmpfs: /tmp
    init: true
    networks: {back: {aliases: [store]}}
networks: {front: , back: }
YAML
cat >compose.override.yaml <<'YAML'
services:
  web: {environment: {LAYER: override}}
YAML
c compose up -d
c exec core-nets-web-1 sh -c 'test $LAYER = override'
get(){ c exec "core-nets-$1-1" wget -T 2 -qO- "http://$2/"; }
get web db | grep -qx data;get web store | grep -qx data
if get proxy db 2>/dev/null;then exit 1;fi
db=$(c inspect core-nets-db-1 | python3 -c 'import sys,json;print(json.load(sys.stdin)[0]["NetworkSettings"]["IPAddress"])')
get web "$db" | grep -qx data
if get proxy "$db" 2>/dev/null;then exit 1;fi
{ get web proxy/ 2>&1 || true; } | grep -q "HTTP/1.1 404"
web=$(c inspect --format '{{.Id}}' core-nets-web-1);proxy=$(c inspect --format '{{.Id}}' core-nets-proxy-1)
# Only members of a changed network are created again.
sed -i 's/back: }$/back: {internal: false}}/' compose.yaml
c compose up -d
test "$(c inspect --format '{{.Id}}' core-nets-web-1)" != "$web"
test "$(c inspect --format '{{.Id}}' core-nets-proxy-1)" = "$proxy"
get web db | grep -qx data
c compose -f compose.yaml up -d
c exec core-nets-web-1 sh -c 'test -z "$LAYER"'
c compose down
test -z "$(c network ls)"
rm compose.override.yaml
ok 'separate networks and several files'

mkdir -p src/deep;echo one >src/a.txt;echo keep >src/skip.log;echo conf >app.conf
cat >compose.yaml <<'YAML'
name: sync
services:
  app:
    image: busybox:1.37
    command: [sh, -c, 'sleep 60']
    init: true
    read_only: false
    user: "1000:1000"
    develop:
      watch:
        - {action: sync, path: ./src, target: /tmp/app, ignore: ["*.log"]}
        - {action: sync+restart, path: ./app.conf, target: /tmp/app.conf}
  link:
    image: busybox:1.37
    command: [sh, -c, 'ln -s /var/lib/hatch-escape /tmp/out; sleep 60']
    init: true
    read_only: false
    develop: {watch: [{action: sync, path: ./src, target: /tmp/out}]}
  fixed:
    image: busybox:1.37
    command: [sleep, "60"]
    init: true
    develop: {watch: [{action: sync, path: ./src, target: /app}]}
YAML
# Not through the function. The PID has to belong to the worker itself.
"$h" core compose watch >watch.log 2>&1 &
watcher=$!
for _ in $(seq 60);do if grep -q Watching watch.log;then break;fi;sleep 0.1;done
file(){ for _ in $(seq 40);do if [[ $(c exec core-sync-app-1 cat "$1" 2>/dev/null) == "$2" ]];then return;fi;sleep 0.1;done;return 1; }
echo two >src/a.txt;echo new >src/deep/b.txt;echo no >src/skip.log
file /tmp/app/a.txt two;file /tmp/app/deep/b.txt new
test "$(c exec core-sync-app-1 stat -c %u:%g /tmp/app/a.txt)" = 1000:1000
if c exec core-sync-app-1 test -e /tmp/app/skip.log;then exit 1;fi
rm src/a.txt
for _ in $(seq 40);do if ! c exec core-sync-app-1 test -e /tmp/app/a.txt;then gone=1;break;fi;sleep 0.1;done
test -n "${gone:-}"
pid(){ c inspect core-sync-app-1 | python3 -c 'import sys,json;print(json.load(sys.stdin)[0]["State"]["Pid"])'; }
old=$(pid);echo changed >app.conf
for _ in $(seq 40);do if [[ $(pid) != "$old" && $(pid) != 0 ]];then break;fi;sleep 0.1;done
test "$(pid)" != "$old";file /tmp/app.conf changed
# A link inside a container must never lead to the host.
test ! -e /var/lib/hatch-escape
grep -q 'fixed: .*read_only: false' watch.log
kill "$watcher";wait "$watcher" 2>/dev/null || true;watcher=
c compose down
ok 'file sync'

# Projects that start and stop side by side must not disturb each other.
for p in a b c d;do
    mkdir "$p"
    printf 'name: side-%s\nservices:\n  x: &s {image: "busybox:1.37", command: [sleep, "60"], init: true}\n  y: *s\n' $p >$p/compose.yaml
done
together(){
    local jobs=() p
    for p in a b c d;do "$h" core compose -f $p/compose.yaml "$@" >/dev/null & jobs+=($!);done
    for p in "${jobs[@]}";do wait "$p";done
}
for _ in $(seq 80);do together up -d;together down;done
test -z "$(c ps -aq)";test -z "$(c network ls)"
ok 'projects side by side'
cd /;rm -rf "$d"
echo 'Compose stack checks passed'
