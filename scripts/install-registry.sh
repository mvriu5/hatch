#!/bin/sh
# Optional, private Ubuntu package extraction. No change to Docker, CNI or apt state.
set -eu
test "$(id -u)" = 0
test "$(uname -m)" = x86_64
if [ -x /usr/bin/skopeo ]; then /usr/bin/skopeo --version; exit 0; fi
install -d -m755 /opt/hatch
root=/opt/hatch/registry
if [ -x "$root/usr/bin/skopeo" ]; then exit 0; fi
tmp=$(mktemp -d /opt/hatch/.registry.XXXXXXXX)
trap 'rm -rf -- "$tmp"' EXIT
cd "$tmp"
apt-get download skopeo libgpgme11t64 golang-github-containers-image golang-github-containers-common
for pkg in ./*.deb; do dpkg-deb -x "$pkg" stage; done
test -s stage/etc/containers/policy.json
LD_LIBRARY_PATH="$tmp/stage/usr/lib/x86_64-linux-gnu" stage/usr/bin/skopeo --version
mv -T stage "$root"
