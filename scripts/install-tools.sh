#!/bin/sh
set -eu
[ "$(id -u)" = 0 ] && [ "$(uname -m)" = x86_64 ] || exit 1
version=2.4.4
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
if [ "${1:-}" != --legacy ]; then
    test -x /usr/sbin/ip
    "$base/crun-1.32" --version
    exit 0
fi
test -x /usr/bin/ctr
test -x /usr/bin/nsenter
dest=$base/tools-$version
if [ ! -e "$dest" ]; then
    tmp=$(mktemp -d "$base/.install.XXXXXX")
    trap 'rm -rf -- "$tmp"' EXIT
    fetch() {
        curl --proto '=https' --proto-redir '=https' -fsSL --max-time 240 --retry 2 -o "$tmp/$1" "$2"
        echo "$3  $tmp/$1" | sha256sum -c -
    }
    fetch buildkit.tgz https://github.com/moby/buildkit/releases/download/v0.35.2/buildkit-v0.35.2.linux-amd64.tar.gz 4c4f173e211d644cc02b04f6af5701d570888edcc28509e2b2835fa1cff49b67
    fetch cni.tgz https://github.com/containernetworking/plugins/releases/download/v1.10.0/cni-plugins-linux-amd64-v1.10.0.tgz ce8603d6a1bd448efba5bd6dc44f38dce349f821aa57e1bb354b52628ebf1853
    mkdir -p "$tmp/out/libexec/cni"
    tar -xzf "$tmp/buildkit.tgz" -C "$tmp/out" --no-same-owner bin/buildctl bin/buildkitd
    tar -xzf "$tmp/cni.tgz" -C "$tmp/out/libexec/cni" --no-same-owner
    mv -T "$tmp/out" "$dest"
fi
test -x "$dest/libexec/cni/bridge"
"$dest/bin/buildkitd" --version
"$dest/bin/buildctl" --version
install -d -m 700 /var/lib/hatch/cni/hatch
conf=/var/lib/hatch/cni
# Preserve the existing bridge, including its IPAM leases, on upgrades.
if ! grep -Eqs '"name"[[:space:]]*:[[:space:]]*"bridge"' "$conf"/*.conflist "$conf"/hatch/*.conflist 2>/dev/null && [ ! -e "$conf/hatch-bridge.conflist" ]; then
    cat > "$conf/hatch-bridge.conflist" <<'EOF'
{
  "cniVersion": "1.0.0",
  "name": "bridge",
  "plugins": [
    {"type":"bridge","bridge":"hatch0","isGateway":true,"ipMasq":true,"hairpinMode":true,
     "ipam":{"type":"host-local","ranges":[[{"subnet":"10.4.0.0/24"}]],"routes":[{"dst":"0.0.0.0/0"}]}},
    {"type":"portmap","capabilities":{"portMappings":true}},
    {"type":"firewall","ingressPolicy":"same-bridge"},
    {"type":"tuning"}
  ]
}
EOF
fi
touch "$base/legacy.enabled"
