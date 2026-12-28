#!/bin/sh
set -eu
marker=/etc/hatch-distribution-id
case "$1" in
    mark) set -C; printf '%s\n' "$2" > "$marker"; exit ;;
    verify) test "$(cat "$marker")" = "$2"; exit ;;
    has-busybox) exec /opt/hatch/hatch-core-linux core image inspect busybox:1.37 >/dev/null 2>&1 ;;
    install) ;;
    *) exit 2 ;;
esac
sh install-tools.sh --core-only
base=/opt/hatch
worker=$base/hatch-core-linux
echo "5774caf8c8829ddd80581b8cb43b49ead741bc07d647c80b857d66674764bae7  $base/crun-1.32" | sha256sum -c -
tmp=$(mktemp -d "$base/.setup.XXXXXXXX")
trap 'rm -f "$tmp/worker" "$tmp/previous"; rmdir "$tmp"' EXIT
install -m 755 hatch-linux "$tmp/worker"
"$tmp/worker" version
if [ -e "$worker" ]; then
    test -f "$worker" && test ! -L "$worker" || exit 1
    if ! cmp -s "$tmp/worker" "$worker"; then
        cp -p "$worker" "$tmp/previous"
        mv -T "$tmp/previous" "$worker.previous"
    fi
fi
mv -T "$tmp/worker" "$worker"
