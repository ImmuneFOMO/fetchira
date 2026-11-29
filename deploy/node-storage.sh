#!/bin/bash
set -euo pipefail
[[ $EUID == 0 ]] || { echo 'node-storage requires root' >&2; exit 1; }
[[ $# == 5 ]] || { echo 'usage: node-storage.sh create|open|close DEVICE NAME MOUNT KEY' >&2; exit 1; }
action=$1 device=$2 name=$3 mountpoint=$4 key=$5
[[ $name =~ ^[a-zA-Z0-9_-]+$ && $mountpoint == /* && -b $device ]] || exit 1
device=$(readlink -f "$device")
mapper=/dev/mapper/$name
[[ $(findmnt -n -o FSTYPE -T "$key") == tmpfs ]] || { echo 'key must be on tmpfs' >&2; exit 1; }
[[ -f $key && ! -L $key && $(stat -c %u "$key") == 0 && $(stat -c %s "$key") == 32 ]] || exit 1
[[ $(stat -c %a "$key") == 400 || $(stat -c %a "$key") == 600 ]] || exit 1
if cryptsetup status "$name" >/dev/null 2>&1; then
    active=$(cryptsetup status "$name" | awk '$1 == "device:" {print $2}')
    [[ $(readlink -f "$active") == "$device" ]] || { echo 'mapper belongs to another device' >&2; exit 1; }
fi
formatted=false
case "$action" in
    create)
        if ! cryptsetup isLuks --type luks2 "$device"; then
            if signatures=$(blkid -p "$device"); then
                echo 'device already contains data' >&2
                exit 1
            else
                probe_status=$?
                [[ $probe_status == 2 && -z $signatures ]] || { echo 'device probe failed or found signatures' >&2; exit 1; }
            fi
            cryptsetup luksFormat --type luks2 --batch-mode --pbkdf-memory 65536 --iter-time 1000 --key-file "$key" "$device"
            formatted=true
        fi
        ;;
    open|close) cryptsetup isLuks --type luks2 "$device" ;;
    *) exit 1 ;;
esac
if [[ $action == close ]]; then
    if mountpoint -q "$mountpoint"; then
        [[ $(readlink -f "$(findmnt -n -o SOURCE --target "$mountpoint")") == "$(readlink -f "$mapper")" ]] || exit 1
        umount "$mountpoint"
    fi
    if cryptsetup status "$name" >/dev/null 2>&1; then cryptsetup close "$name"; fi
    exit 0
fi
if ! cryptsetup status "$name" >/dev/null 2>&1; then
    cryptsetup open --type luks2 --key-file "$key" "$device" "$name"
fi
if [[ $formatted == true ]]; then
    mkfs.ext4 -q -O quota,project -E quotatype=prjquota "$mapper"
fi
kind=$(blkid -p -o value -s TYPE "$mapper")
[[ $kind == ext4 ]] || { echo 'expected ext4 filesystem' >&2; exit 1; }
mkdir -p "$mountpoint"
if mountpoint -q "$mountpoint"; then
    [[ $(readlink -f "$(findmnt -n -o SOURCE --target "$mountpoint")") == "$(readlink -f "$mapper")" ]] || exit 1
else
    [[ -z $(ls -A "$mountpoint") ]] || { echo 'mount directory is not empty' >&2; exit 1; }
    mount -o nodev,nosuid,prjquota "$mapper" "$mountpoint"
fi
options=$(findmnt -n -o OPTIONS --target "$mountpoint")
for required in nodev nosuid prjquota; do
    [[ ,$options, == *,$required,* ]] || { echo "mount requires $required" >&2; exit 1; }
done
