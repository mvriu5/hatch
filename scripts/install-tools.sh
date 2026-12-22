#!/bin/sh
set -eu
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
[ "${1:-}" = --with-buildkit ] || exit 0
dest=$base/buildkit
if [ ! -e "$dest" ]; then
    tmp=$(mktemp -d "$base/.install.XXXXXX")
    trap 'rm -rf -- "$tmp"' EXIT
    fetch() {
        curl --proto '=https' --proto-redir '=https' -fsSL --max-time 240 --retry 2 -o "$tmp/$1" "$2"
        echo "$3  $tmp/$1" | sha256sum -c -
    }
    fetch buildkit.tgz https://github.com/moby/buildkit/releases/download/v0.35.2/buildkit-v0.35.2.linux-amd64.tar.gz 4c4f173e211d644cc02b04f6af5701d570888edcc28509e2b2835fa1cff49b67
    mkdir -p "$tmp/out"
    tar -xzf "$tmp/buildkit.tgz" -C "$tmp/out" --no-same-owner bin/buildctl bin/buildkitd
    mv -T "$tmp/out" "$dest"
fi
"$dest/bin/buildkitd" --version
"$dest/bin/buildctl" --version
