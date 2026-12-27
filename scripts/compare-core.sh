#!/bin/bash
set -euo pipefail
if [[ $1 != --private ]];then
  exec bash scripts/core-isolated.sh busybox:1.37 -- bash "$0" --private "$@"
fi
shift
[[ $# == 2 ]]
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
[[ $(findmnt -n -o PROPAGATION -T /run) == private ]]
if [[ -S /run/docker.sock ]]; then mount --bind /dev/null /run/docker.sock; fi
exec python3 scripts/compare-core.py "$@"
