#!/bin/bash
# Overlay roots, users, capabilities, logs, reconciliation and resume.
# Run through core-isolated.sh with busybox:1.37 and nginx:1.31.10-alpine-otel.
set -euo pipefail
trap 'echo "Failed in line $LINENO" >&2' ERR
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if ! mountpoint -q /var/lib/hatch;then echo 'Run through core-isolated.sh' >&2;exit 1;fi
c(){ "$h" core "$@"; }
ok(){ echo "ok: $*"; }
base=/var/lib/hatch/core
d=$(mktemp -d)
cd "$d"

# A container only stores its own changes. The image stays unchanged.
id=$(c create --writable busybox:1.37 sh -c 'echo x >/mine; rm /bin/vi; sleep 60')
test -f "$base/containers/$id/lower"
test "$(du -sk "$base/containers/$id" | cut -f1)" -lt 200
c start "$id";sleep 0.3
c exec "$id" test -f /mine
test -z "$(find "$base"/images/*/rootfs -name mine)"
ls "$base"/images/*/rootfs/bin/vi >/dev/null
c kill "$id";c start "$id";sleep 0.2
c exec "$id" test -f /mine
if grep -q "$id" /proc/self/mountinfo;then echo 'Overlay leaked into the host';exit 1;fi
ok overlay

# Removing a tag keeps running containers. The last one frees the image.
c rmi busybox:1.37
if c create busybox:1.37 true 2>/dev/null;then exit 1;fi
c kill "$id";c start "$id";sleep 0.2
c exec "$id" test -f /mine
layer=$(cat "$base/containers/$id/lower")
cp -a "$base/images/$layer" "$d/copy"
c rm -f "$id"
test ! -e "$base/images/$layer"
python3 - "$d/copy/image" <<'PY'
import json,sys
p=sys.argv[1];v=json.load(open(p));v["ref"]="busybox:1.37";json.dump(v,open(p,"w"))
PY
# Images imported by older versions may have a private root directory.
chmod 700 "$d/copy/rootfs"
mv "$d/copy" "$base/images/$layer"
ok 'image references'

test "$(c run --rm busybox:1.37 id -u)" = 0
id=$(c create --user 1000:1000 busybox:1.37 sh -c 'id -u; ls / >/dev/null && echo readable; grep CapEff /proc/self/status')
c start "$id";c wait "$id" >/dev/null
c logs "$id" | grep -qx 1000;c logs "$id" | grep -qx readable
c logs "$id" | grep -q 0000000000000000
c rm "$id"
id=$(c create --cap-add CHOWN --writable busybox:1.37 sh -c 'touch /a;chown 5 /a && stat -c %u /a')
c start "$id";test "$(c wait "$id")" = 0;c logs "$id" | grep -qx 5;c rm "$id"
id=$(c create --writable busybox:1.37 sh -c 'touch /a;chown 5 /a')
c start "$id";test "$(c wait "$id")" = 1;c rm "$id"
if c create --cap-add SYS_ADMIN busybox:1.37 true 2>/dev/null;then exit 1;fi
if c create -v /etc:/mnt busybox:1.37 true 2>/dev/null;then exit 1;fi
ok 'users and capabilities'

id=$(c create --log-max-size 100k busybox:1.37 sh -c 'i=0;while [ $i -lt 20000 ];do echo "line $i";i=$((i+1));done;sleep 1.5;echo end;sleep 0.5')
c start "$id"
c logs -f --tail 0 "$id" >follow &
wait $!
grep -qx end follow
test -s "$base/containers/$id/output.1"
# Rotation keeps the newest lines contiguous.
c logs "$id" | grep '^line' | awk '{if(n!=""&&$2!=n+1)exit 1;n=$2}END{exit n!=19999}'
test "$(c logs --tail 1 "$id")" = end
c rm "$id"
ok 'log rotation and follow'

mkdir site;echo one >site/index.html
echo 'GREETING=from-env' >.env
printf 'EXTRA=file\nGREETING=lower\n' >web.env
write(){ cat >compose.yaml <<YAML
name: feat
services:
  web:
    image: busybox:1.37
    command: [sh, -c, 'trap "exit 0" TERM; httpd -f -p 8080 -h /site & wait']
    env_file: web.env
    environment: {GREETING: "\${GREETING}", LEVEL: "$1"}
    volumes: ["./site:/site:ro", "./made:/made"]
    healthcheck: {test: [CMD, wget, -qO-, "http://127.0.0.1:8080/"], interval: 30s}
  app:
    image: busybox:1.37
    entrypoint: [sleep]
    command: "60"
    restart: unless-stopped
    depends_on: {web: {condition: service_healthy}}
  tool: {image: "busybox:1.37", command: [sh, -c, 'trap "exit 0" TERM; sleep 60 & wait'], profiles: [debug]}
YAML
}
write 1
begin=$(date +%s)
c compose up -d
# The regular interval is 30 seconds. An early probe has to succeed sooner.
test $(($(date +%s)-begin)) -lt 10
test "$(c compose ps | wc -l)" = 2
c exec core-feat-web-1 sh -c 'test $GREETING$EXTRA$LEVEL = from-envfile1'
echo two >site/index.html
c exec core-feat-app-1 wget -qO- http://web:8080/ | grep -qx two
test -d made
web=$(c inspect --format '{{.Id}}' core-feat-web-1);app=$(c inspect --format '{{.Id}}' core-feat-app-1)
c compose up -d
test "$(c inspect --format '{{.Id}}' core-feat-web-1)" = "$web"
write 2
c compose up -d
test "$(c inspect --format '{{.Id}}' core-feat-web-1)" != "$web"
test "$(c inspect --format '{{.Id}}' core-feat-app-1)" = "$app"
reach(){ for _ in $(seq 20);do if c exec core-feat-app-1 wget -qO- http://web:8080/ 2>/dev/null | grep -qx two;then return;fi;sleep 0.1;done;return 1; }
begin=$(date +%s)
reach
# The new container reuses the address. A stale neighbor entry must not block it.
test $(($(date +%s)-begin)) -lt 5
ok 'compose reconcile, bind mounts and variables'
c compose --profile debug up -d
test "$(c compose ps | wc -l)" = 3
sed -i '/^  tool:/d' compose.yaml
c compose up -d --remove-orphans
test "$(c compose ps | wc -l)" = 2
ok 'profiles and orphans'

# An empty runtime directory is what a WSL restart leaves behind.
touch "$base/containers/$app/manual-stop"
echo 1 >/sys/fs/cgroup/hatch-core/$app/cgroup.kill
echo 1 >/sys/fs/cgroup/hatch-core/$(c inspect --format '{{.Id}}' core-feat-web-1)/cgroup.kill
sleep 1
rm "$base/containers/$app/manual-stop"
python3 - "$base/containers/$app/state" <<'PY'
import json,sys
p=sys.argv[1];v=json.load(open(p));v.update(Running=True,Status="running",Pid=999999);json.dump(v,open(p,"w"))
PY
rm /run/hatch-core/boot
(sleep 2) | "$h" core-session >/dev/null
test "$(c inspect --format '{{.State.Status}}' core-feat-app-1)" = running
test "$(c inspect --format '{{.State.Status}}' core-feat-web-1)" != running
c compose down -v
ok 'resume after restart'

cat >compose.yaml <<'YAML'
name: caps
x-hatch: compatible
services:
  web: {image: "nginx:1.31.10-alpine-otel"}
YAML
c compose up -d;sleep 1
c exec core-caps-web-1 wget -qO- http://127.0.0.1/ | grep -qi 'welcome to nginx'
c compose down
ok 'unmodified nginx image'
cd /;rm -rf "$d"
echo 'Core feature checks passed'
