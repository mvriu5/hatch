#!/bin/sh
# Ubuntu amd64. Download the distribution-signed package into a private directory.
set -eu
test "$(id -u)" = 0
test "$(uname -m)" = x86_64
install -d -m 755 /opt/hatch
if [ -x /usr/bin/umoci ]; then /usr/bin/umoci --version; exit 0; fi
if [ -x /opt/hatch/umoci ]; then /opt/hatch/umoci --version; exit 0; fi
tmp=$(mktemp -d /opt/hatch/.unpack.XXXXXXXX)
trap 'rm -rf -- "$tmp"' EXIT
cd "$tmp"
apt-get download umoci
dpkg-deb -x ./umoci_*_amd64.deb out
./out/usr/bin/umoci --version
install -m 755 out/usr/bin/umoci "$tmp/umoci"
mv -T "$tmp/umoci" /opt/hatch/umoci
