#!/bin/sh
set -eu
[ "$(id -u)" = 0 ] && [ "$(uname -m)" = x86_64 ] || exit 1
version=2.4.4
sha=736d77feb4f615641dfcc0f4d2a3c6a7aa015012e392a0771f18d1e68cf63772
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
if [ "${1:-}" = --core-only ]; then
    test -x /usr/sbin/ip
    "$base/crun-1.32" --version
    exit 0
fi
dest=$base/tools-$version
if [ -e "$dest" ]; then
    test -x "$dest/bin/nerdctl"
    "$dest/bin/nerdctl" --version
    exit 0
fi
install -d -m 755 "$base"
tmp=$(mktemp -d "$base/.install.XXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
curl --proto '=https' --proto-redir '=https' -fsSL --max-time 240 --retry 2 -o "$tmp/tools.tgz" "https://github.com/containerd/nerdctl/releases/download/v$version/nerdctl-full-$version-linux-amd64.tar.gz"
echo "$sha  $tmp/tools.tgz" | sha256sum -c -
mkdir "$tmp/out"
tar -xzf "$tmp/tools.tgz" -C "$tmp/out" --no-same-owner bin/nerdctl bin/buildctl bin/buildkitd libexec/cni
"$tmp/out/bin/nerdctl" --version
mv -T "$tmp/out" "$dest"
