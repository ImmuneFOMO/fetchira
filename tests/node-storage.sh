#!/bin/bash
set -euo pipefail
[[ $EUID == 0 ]] || { echo 'test requires root' >&2; exit 1; }
dmsetup version >/dev/null 2>&1 || { echo 'kernel device-mapper support is required' >&2; exit 1; }
script=$(realpath "${1:-deploy/node-storage.sh}")
mkdir -p /data/home/tmp
work=$(mktemp -d /data/home/tmp/node-storage.XXXXXX)
keys=$(mktemp -d /run/node-storage.XXXXXX)
name=node-test-$$
loop=
cleanup() {
    mountpoint -q "$work/mount" && umount "$work/mount"
    cryptsetup status "$name" >/dev/null 2>&1 && cryptsetup close "$name"
    [[ -n $loop ]] && losetup -d "$loop"
    rm -rf "$work" "$keys"
}
trap cleanup EXIT
head -c 32 /dev/urandom > "$keys/disk.key"
chmod 400 "$keys/disk.key"
truncate -s 64M "$work/disk"
loop=$(losetup --find --show "$work/disk")
reject_create() {
    before=$(sha256sum "$work/disk")
    if "$script" create "$loop" "$name" "$work/mount" "$keys/disk.key"; then
        echo 'create accepted an unsafe device' >&2
        exit 1
    fi
    [[ $(sha256sum "$work/disk") == "$before" ]]
}
printf 'label: gpt\n' | sfdisk "$loop"
reject_create
wipefs --all "$loop"
mkfs.ext4 -q "$loop"
reject_create
wipefs --all "$loop"
mkdir "$work/bin"
cat > "$work/bin/blkid" <<'PROBE'
#!/bin/bash
if [[ $PROBE_STATUS == 0 || $PROBE_STATUS == 2 ]]; then echo 'SIGNATURE=unknown'; fi
exit "$PROBE_STATUS"
PROBE
chmod +x "$work/bin/blkid"
for probe_status in 0 1 2 4 8; do
    PATH="$work/bin:$PATH" PROBE_STATUS=$probe_status reject_create
done
cryptsetup luksFormat --type luks2 --batch-mode --pbkdf-memory 65536 --iter-time 1000 --key-file "$keys/disk.key" "$loop"
reject_create
cryptsetup close "$name"
wipefs --all "$loop"
"$script" create "$loop" "$name" "$work/mount" "$keys/disk.key"
printf 'persistent test data' > "$work/mount/probe"
"$script" create "$loop" "$name" "$work/mount" "$keys/disk.key"
[[ $(cat "$work/mount/probe") == 'persistent test data' ]]
"$script" close "$loop" "$name" "$work/mount" "$keys/disk.key"
"$script" close "$loop" "$name" "$work/mount" "$keys/disk.key"
"$script" open "$loop" "$name" "$work/mount" "$keys/disk.key"
"$script" open "$loop" "$name" "$work/mount" "$keys/disk.key"
[[ $(cat "$work/mount/probe") == 'persistent test data' ]]
"$script" close "$loop" "$name" "$work/mount" "$keys/disk.key"
echo 'LUKS2 create/open/write/close/reopen: passed'
