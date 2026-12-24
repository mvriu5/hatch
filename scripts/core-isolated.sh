#!/bin/bash
# Ubuntu root. Run a check against a private catalog. The real containers,
# images, volumes and runtime state stay hidden and untouched.
# Usage: core-isolated.sh [IMAGE ...] -- COMMAND [ARG ...]
set -euo pipefail
if [[ ${1:-} != --inside ]];then
    exec unshare --mount --propagation private bash "$0" --inside "$(readlink /proc/self/ns/mnt)" "$@"
fi
test "$(readlink /proc/self/ns/mnt)" != "$2"
shift 2
images=()
while [[ $1 != -- ]];do images+=("$1");shift;done
shift
# Overlay layers need a regular Linux filesystem.
root=$(mktemp -d /var/tmp/hatch-isolated.XXXXXXXX)
finish(){
    code=$?
    # Stop leftovers of a failed check before their files disappear.
    for d in "$root"/core/containers/*/;do
        kill="/sys/fs/cgroup/hatch-core/$(basename "$d")/cgroup.kill"
        if [[ -e $kill ]];then touch "$d/manual-stop";echo 1 >"$kill";fi
    done
    sleep 0.3
    umount /var/lib/hatch
    rm -rf --one-file-system "$root"
    exit $code
}
trap finish EXIT
mkdir -p "$root/core/images"
chmod -R 700 "$root"
for image in "${images[@]}";do
    found=
    for dir in /var/lib/hatch/core/images/*/;do
        if grep -qF "\"ref\":\"$image\"" "$dir/image";then
            cp -a --reflink=auto "$dir" "$root/core/images/";found=1
            if [[ -f $dir/layers ]];then
                mkdir -p "$root/core/layers"
                for layer in $(tr -d '[]"' <"$dir/layers" | tr , ' ');do
                    if [[ ! -e $root/core/layers/$layer ]];then
                        cp -a --reflink=auto "/var/lib/hatch/core/layers/$layer" "$root/core/layers/"
                    fi
                done
            fi
        fi
    done
    if [[ -z $found ]];then echo "Image $image missing in Core" >&2;exit 1;fi
done
mount --bind "$root" /var/lib/hatch
mkdir -p /run/hatch-core /run/netns /run/hatch
for path in /run/hatch-core /run/netns /run/hatch;do mount -t tmpfs -o mode=700 tmpfs "$path";done
"$@"
