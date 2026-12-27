#!/bin/sh
# Only run in an instance created by install-distro.ps1.
set -eu
test "$(id -u)" = 0
test "$(uname -m)" = x86_64
. /etc/os-release
if [ "$ID" != ubuntu ] || [ "$VERSION_ID" != 24.04 ]; then
    echo 'Hatch provisioning requires Ubuntu 24.04 amd64.' >&2
    exit 1
fi
export DEBIAN_FRONTEND=noninteractive
apt-get -o APT::Update::Error-Mode=any update
apt-get install --no-install-recommends -y ca-certificates curl iproute2 iptables coreutils gzip tar util-linux procps
test -x /usr/sbin/ip
test -x /usr/sbin/iptables-restore
test -r /sys/fs/cgroup/cgroup.controllers
