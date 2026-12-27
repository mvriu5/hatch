#!/bin/sh
set -eu
if [ "$#" -gt 1 ] || { [ "$#" -eq 1 ] && [ "$1" != --core-only ]; }; then
    echo 'Usage: install-tools.sh [--core-only]' >&2
    exit 2
fi
[ "$(id -u)" = 0 ] && [ "$(uname -m)" = x86_64 ] || exit 1
base=/opt/hatch
install -d -m 755 "$base"
if [ ! -x "$base/crun-1.32" ]; then
    tmp_crun=$(mktemp "$base/.crun.XXXXXX")
    trap 'rm -f -- "$tmp_crun"' EXIT
    curl --proto '=https' --proto-redir '=https' -fsSL --max-time 120 --retry 2 -o "$tmp_crun" https://github.com/containers/crun/releases/download/1.32/crun-1.32-linux-amd64
    echo "5774caf8c8829ddd80581b8cb43b49ead741bc07d647c80b857d66674764bae7  $tmp_crun" | sha256sum -c -
    chmod 755 "$tmp_crun"
    mv -T "$tmp_crun" "$base/crun-1.32"
    trap - EXIT
fi
test -x /usr/sbin/ip
"$base/crun-1.32" --version
